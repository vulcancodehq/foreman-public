//! Typed calls to `foremand`, `foreman-reviewerd` and `foreman-brokerd`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_ipc::peer::resolve_configured_sidecar_expected_peer_uid;
use foreman_ipc::{
    BrokerRpcClient, IpcError, UnixRpcPool, UnixRpcPoolConfig, current_euid, verify_peer_uid,
};
use foreman_protocol::observability::{ListJobsParams, ListJobsResult, ReviewJobSummary};
use foreman_protocol::{
    CancelParams, CheckRecordOutcomeParams, CheckRecordOutcomeResult,
    DEFAULT_BROKER_MAX_FRAME_BYTES, EventsSubscribeParams, FrameReader, LaneResumeReason,
    LaneState, LaunchBatchResult, LaunchEntry, LaunchQueueCancelParams, LaunchQueueCancelResult,
    MAX_CONTROL_FRAME_BYTES, OpenPrRefinement, ReconcileActionEntry, ReconcileResult,
    RefineApplyParams, RefineBriefParams, RefineBriefResult, RefineNextParams, RefineNextResult,
    RefineRefreshParams, RefineResult, RepoConfigParams, RepoConfigResult, RepoLaneRow,
    RepoLanesParams, RepoLanesResult, RepoStateResult, RpcPayload, RpcRequest, RpcResponse,
    SocketEndpoint, write_json_frame,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::net::UnixStream;

use crate::config::CoordinatorConfig;
use crate::error::{CoordError, CoordResult};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const LANE_TIMEOUT: Duration = Duration::from_secs(180);
const EVENT_BATCH_MS: u64 = 500;
const STREAM_SLACK: Duration = Duration::from_secs(30);
const OLDER_FOREMAND_CALLERS_RULE: &str = "architecture-callers";

#[derive(Debug, Clone, Deserialize)]
pub struct StatusLane {
    pub attempt_id: String,
    pub issue: u64,
    pub state: LaneState,
    #[serde(default)]
    pub capability_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonStatus {
    #[serde(default)]
    disable_auto_merge: bool,
    /// Absent unless the daemon runs in PR-only mode.
    #[serde(default, deserialize_with = "present")]
    relay_policy_error: Option<Value>,
    pub mirrors_dir: PathBuf,
    pub lanes: Vec<StatusLane>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl DaemonStatus {
    /// Fails unless `foremand` never merges and confirmed that the running relay refuses to merge.
    pub fn require_pr_only(&self) -> Result<(), String> {
        if !self.disable_auto_merge {
            return Err("foremand does not report disable_auto_merge".into());
        }
        match &self.relay_policy_error {
            Some(Value::Null) => Ok(()),
            Some(_) => Err("foremand reports a relay policy error".into()),
            None => Err("foremand does not report the relay policy".into()),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoFacts {
    pub repo: String,
    pub default_branch: String,
    #[serde(default)]
    pub default_sha: Option<String>,
    #[serde(default)]
    pub last_sync_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Candidates {
    pub candidates: Vec<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Inclusion {
    pub issue: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PlanScope {
    #[serde(default)]
    pub prerequisites: Option<Vec<Inclusion>>,
    #[serde(default)]
    pub recovery: Option<Vec<Inclusion>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanFacts {
    pub paused: bool,
    pub batch: Vec<u64>,
    pub refinement: Candidates,
    #[serde(default)]
    pub scope: Option<PlanScope>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub repo: RepoFacts,
    pub plan: PlanFacts,
    pub event_cursor: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReviewerFacts {
    pub model: Option<String>,
    #[serde(default)]
    pub pr_job_allowance: Option<u32>,
    /// The reviews that a workflow change needs. 0 without an escalated panel, as from an older
    /// `foreman-reviewerd`.
    #[serde(default)]
    pub workflow_panel_tracks: u32,
}

/// Why a wait for events ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Events {
    Received { last_seq: u64 },
    Idle,
}

/// The client of a sidecar, or why its account could not be resolved. Only calls to that sidecar
/// fail then.
#[derive(Clone)]
pub struct Sidecar<T>(Result<T, String>);

impl<T> Sidecar<T> {
    pub fn get(&self) -> CoordResult<&T> {
        self.0
            .as_ref()
            .map_err(|error| CoordError::Config(error.clone()))
    }
}

pub struct Services {
    repo: String,
    goal: Value,
    foremand: UnixRpcPool,
    reviewer: Sidecar<UnixRpcPool>,
    pub broker: Sidecar<BrokerRpcClient>,
}

fn pool(path: &Path, uid: Option<u32>, frame: usize) -> UnixRpcPool {
    UnixRpcPool::new(
        path.to_path_buf(),
        UnixRpcPoolConfig {
            max_idle: 1,
            timeout: CALL_TIMEOUT,
            max_read_frame_bytes: frame,
            max_write_frame_bytes: frame,
            expected_peer_uid: uid,
            ..UnixRpcPoolConfig::default()
        },
    )
}

impl Services {
    pub fn new(config: &CoordinatorConfig, goal: Value) -> Self {
        let sidecar = |path: &Path, endpoint, frame| {
            resolve_configured_sidecar_expected_peer_uid(path, endpoint, None)
                .map(|uid| pool(path, uid, frame))
                .map_err(|error| error.to_string())
        };
        let reviewer = sidecar(
            &config.reviewer_socket,
            SocketEndpoint::Reviewer,
            MAX_CONTROL_FRAME_BYTES,
        );
        let broker = sidecar(
            &config.broker_socket,
            SocketEndpoint::Broker,
            DEFAULT_BROKER_MAX_FRAME_BYTES,
        );
        Self {
            repo: config.repo.clone(),
            goal,
            foremand: pool(
                &config.foremand_socket,
                Some(current_euid()),
                MAX_CONTROL_FRAME_BYTES,
            ),
            reviewer: Sidecar(reviewer),
            broker: Sidecar(broker.map(BrokerRpcClient::from_pool)),
        }
    }

    /// Fails unless the accounts of both sidecars are known.
    pub fn require_sidecars(&self) -> CoordResult<()> {
        self.reviewer.get()?;
        self.broker.get()?;
        Ok(())
    }

    async fn read<T: DeserializeOwned>(&self, op: &str, params: Value) -> CoordResult<T> {
        Ok(self.foremand.call_typed_idempotent(op, params).await?)
    }

    async fn act<T: DeserializeOwned>(&self, op: &str, params: Value) -> CoordResult<T> {
        let call = self
            .foremand
            .call_typed_with_timeout(op, params, LANE_TIMEOUT);
        Ok(Box::pin(call).await?)
    }

    pub async fn status(&self) -> CoordResult<DaemonStatus> {
        self.read("status", json!({ "repo": self.repo })).await
    }

    /// The bare mirror from which the judge's checkout is copied.
    pub fn mirror(&self, status: &DaemonStatus) -> PathBuf {
        status
            .mirrors_dir
            .join("mirrors")
            .join(format!("{}.git", self.repo))
    }

    /// The numbers of every issue that `foremand` knows.
    pub async fn issues(&self) -> CoordResult<Vec<u64>> {
        let state: RepoStateResult = self
            .read("repo.state", json!({ "repo": self.repo }))
            .await?;
        Ok(state.issues.into_iter().map(|issue| issue.number).collect())
    }

    pub async fn snapshot(&self) -> CoordResult<Snapshot> {
        let params = json!({ "repo": self.repo, "goal": self.goal });
        self.read("bootstrap", params).await
    }

    pub async fn lanes(&self) -> CoordResult<Vec<RepoLaneRow>> {
        let params = json!(RepoLanesParams {
            repo: self.repo.clone(),
            all: true,
        });
        let result: RepoLanesResult = self.read("repo.lanes", params).await?;
        Ok(result.lanes)
    }

    pub async fn repo_config(&self, route: &str) -> CoordResult<RepoConfigResult> {
        let params = RepoConfigParams {
            repo: self.repo.clone(),
            explain: true,
            route: Some(route.to_owned()),
        };
        self.read("repo.config", json!(params)).await
    }

    pub async fn reconcile(&self) -> CoordResult<Vec<ReconcileActionEntry>> {
        let params = json!({ "repo": self.repo, "goal": self.goal });
        let result: ReconcileResult = self.read("reconcile", params).await?;
        Ok(result.actions)
    }

    pub async fn refine_next(&self) -> CoordResult<RefineNextResult> {
        let params = RefineNextParams {
            repo: self.repo.clone(),
            tried: Vec::new(),
            written: Vec::new(),
            in_progress: Vec::new(),
            count: None,
            goal: Some(self.goal.clone()),
            limit: None,
            today: None,
        };
        self.read("refine.next", json!(params)).await
    }

    pub async fn refine_brief(
        &self,
        issue: u64,
        open_pr: Option<&OpenPrRefinement>,
    ) -> CoordResult<RefineBriefResult> {
        let params = RefineBriefParams {
            repo: self.repo.clone(),
            issue,
            goal: Some(self.goal.clone()),
            force: false,
            today: None,
            open_pr: open_pr.cloned(),
        };
        self.read("refine.brief", json!(params)).await
    }

    /// Asks whether `foremand` would accept an unverified draft for an issue revision. Writes
    /// nothing.
    pub async fn refine_preview(
        &self,
        issue: u64,
        draft: (&str, &str),
        open_pr: Option<&OpenPrRefinement>,
    ) -> CoordResult<RefineResult> {
        self.submit_draft(issue, draft, None, open_pr).await
    }

    pub async fn refine_apply(
        &self,
        issue: u64,
        draft: &crate::state::VerifiedDraft,
        open_pr: Option<&OpenPrRefinement>,
    ) -> CoordResult<RefineResult> {
        let verified = Some(draft.sha256.clone());
        let content = (draft.markdown.as_str(), draft.revision.as_str());
        self.submit_draft(issue, content, verified, open_pr).await
    }

    async fn submit_draft(
        &self,
        issue: u64,
        (markdown, revision): (&str, &str),
        verified_sha256: Option<String>,
        open_pr: Option<&OpenPrRefinement>,
    ) -> CoordResult<RefineResult> {
        let params = RefineApplyParams {
            repo: self.repo.clone(),
            issue,
            draft_body: markdown.to_owned(),
            dry_run: verified_sha256.is_none(),
            verified_sha256,
            validate_visual: true,
            expect_revision: Some(revision.to_owned()),
            basis: None,
            goal: Some(self.goal.clone()),
            today: None,
            open_pr: open_pr.cloned(),
        };
        let mut result: RefineResult = self.act("refine.apply", json!(params)).await?;
        for gap in &mut result.gaps {
            if gap.rule == OLDER_FOREMAND_CALLERS_RULE {
                "callers-required".clone_into(&mut gap.rule);
            }
        }
        Ok(result)
    }

    pub async fn refine_refresh(&self, issue: u64, revision: &str) -> CoordResult<RefineResult> {
        let params = RefineRefreshParams {
            repo: self.repo.clone(),
            issue,
            expect_revision: Some(revision.to_owned()),
            dry_run: false,
            goal: Some(self.goal.clone()),
            today: None,
        };
        self.act("refine.refresh", json!(params)).await
    }

    pub async fn launch(
        &self,
        issue: u64,
        route: &str,
        dry_run: bool,
    ) -> CoordResult<Option<LaunchEntry>> {
        let params = json!({
            "repo": self.repo,
            "issues": [issue],
            "route": route,
            "dry_run": dry_run,
            "goal": self.goal,
        });
        let result: LaunchBatchResult = self.act("launch", params).await?;
        Ok(result
            .launched
            .into_iter()
            .find(|entry| entry.issue == issue))
    }

    pub async fn resume(
        &self,
        attempt_id: &str,
        reason: LaneResumeReason,
        note: Option<&str>,
    ) -> CoordResult<()> {
        let mut params = json!({
            "attempt_id": attempt_id,
            "reason": reason,
            "goal": self.goal,
        });
        if let Some(note) = note {
            params["resume_note"] = json!(note);
        }
        let _: Value = self.act("resume", params).await?;
        Ok(())
    }

    pub async fn stop(&self, attempt_id: &str) -> CoordResult<()> {
        let _: Value = self
            .act("stop", json!({ "attempt_id": attempt_id }))
            .await?;
        Ok(())
    }

    /// Posts one comment of a check's result.
    pub async fn check_record_outcome(
        &self,
        params: CheckRecordOutcomeParams,
    ) -> CoordResult<CheckRecordOutcomeResult> {
        self.act("check.record_outcome", json!(params)).await
    }

    /// The GitHub App as which `foremand` posts results.
    pub async fn control_plane_app_id(&self) -> CoordResult<u64> {
        #[derive(Deserialize)]
        struct Ping {
            control_plane_app_id: Option<u64>,
        }
        let broker = self.broker.get()?;
        let ping: Ping = broker
            .call_typed_idempotent("broker.ping", Value::Null)
            .await?;
        ping.control_plane_app_id
            .filter(|id| *id != 0)
            .ok_or_else(|| CoordError::answer("brokerd", "no control-plane GitHub App"))
    }

    pub async fn cancel_queued(&self, issue: u64) -> CoordResult<bool> {
        let params = LaunchQueueCancelParams {
            repo: self.repo.clone(),
            issue,
            dry_run: false,
        };
        let result: LaunchQueueCancelResult =
            self.act("launch.queue_cancel", json!(params)).await?;
        Ok(result.cancelled)
    }

    pub async fn reviewer(&self) -> CoordResult<ReviewerFacts> {
        Ok(self
            .reviewer
            .get()?
            .call_typed_idempotent("reviewer.ping", Value::Null)
            .await?)
    }

    /// Every job of the repository, or of one pull request.
    pub async fn review_jobs(&self, pr: Option<u64>) -> CoordResult<Vec<ReviewJobSummary>> {
        let mut params = ListJobsParams {
            repo: Some(self.repo.clone()),
            pr,
            ..ListJobsParams::default()
        };
        let mut jobs = Vec::new();
        loop {
            let page: ListJobsResult = self
                .reviewer
                .get()?
                .call_typed_idempotent("reviewer.list_jobs", json!(params))
                .await?;
            jobs.extend(page.jobs);
            match page.next_cursor {
                Some(next) if params.cursor.as_ref() != Some(&next) => params.cursor = Some(next),
                Some(_) => return Err(CoordError::answer("reviewerd", "the cursor stands still")),
                None => return Ok(jobs),
            }
        }
    }

    pub async fn active_review_jobs(&self) -> CoordResult<Vec<ReviewJobSummary>> {
        let mut jobs = self.review_jobs(None).await?;
        jobs.retain(is_active);
        Ok(jobs)
    }

    pub async fn cancel_review(&self, job_id: String) -> CoordResult<()> {
        let params = CancelParams {
            job_id: Some(job_id),
            reason: Some("coordinator emergency stop".into()),
            ..CancelParams::default()
        };
        let _: Value = self
            .reviewer
            .get()?
            .call_typed("reviewer.cancel", json!(params))
            .await?;
        Ok(())
    }

    /// Revokes a lane capability. Revoking a revoked one confirms that it is revoked.
    pub async fn confirm_revoked(&self, capability_id: &str) -> CoordResult<()> {
        #[derive(Deserialize)]
        struct Revoked {
            revoked: bool,
        }
        let answer: Revoked = self
            .broker
            .get()?
            .call_typed(
                "broker.capability.revoke",
                json!({ "cap_id": capability_id }),
            )
            .await?;
        if answer.revoked {
            Ok(())
        } else {
            Err(CoordError::answer(
                "brokerd",
                "the capability is not revoked",
            ))
        }
    }

    /// Waits for events after `since`, at most `max_wait`.
    pub async fn wait_for_events(&self, since: u64, max_wait: Duration) -> CoordResult<Events> {
        let params = EventsSubscribeParams {
            repo: Some(self.repo.clone()),
            since_seq: Some(since),
            limit: None,
            batch_window_ms: Some(EVENT_BATCH_MS),
            max_wait_secs: Some(max_wait.as_secs().clamp(1, 3_600)),
        };
        let stream = read_events(self.foremand.socket_path(), json!(params), since);
        tokio::time::timeout(max_wait + STREAM_SLACK, stream)
            .await
            .map_err(|_| IpcError::Timeout(max_wait + STREAM_SLACK))?
    }
}

pub fn is_active(job: &ReviewJobSummary) -> bool {
    matches!(job.state.as_str(), "queued" | "running")
}

async fn read_events(socket: &Path, params: Value, since: u64) -> CoordResult<Events> {
    let mut stream = UnixStream::connect(socket).await?;
    verify_peer_uid(&stream, current_euid())?;
    let request = RpcRequest::new("events.subscribe", params);
    write_json_frame(&mut stream, &request, MAX_CONTROL_FRAME_BYTES)
        .await
        .map_err(IpcError::from)?;
    let mut reader = FrameReader::new();
    let mut last_seq = since;
    loop {
        let response: RpcResponse = reader
            .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .await
            .map_err(IpcError::from)?
            .ok_or(IpcError::UnexpectedEof)?;
        if response.id != request.id {
            return Err(CoordError::answer("foremand", "a mismatched event stream"));
        }
        match response.payload {
            RpcPayload::StreamChunk { result } => {
                let seq = result["seq"]
                    .as_u64()
                    .ok_or_else(|| CoordError::answer("foremand", "an event without seq"))?;
                last_seq = last_seq.max(seq);
            }
            RpcPayload::StreamDone { .. } if last_seq > since => {
                return Ok(Events::Received { last_seq });
            }
            RpcPayload::StreamDone { .. } => return Ok(Events::Idle),
            RpcPayload::Err { error } => return Err(IpcError::from_rpc_error(error).into()),
            RpcPayload::Ok { .. } => {
                return Err(CoordError::answer("foremand", "no event stream"));
            }
        }
    }
}
