//! Core `QadService` orchestration and dual-listener `QadServer` Unix-domain socket daemon.
//!
//! Binds BOTH `/var/run/foreman/qa/qa-lane.sock` ([`QaChannel::Lane`]) and
//! `/var/run/foreman/qa/qa-founder.sock` ([`QaChannel::Founder`]) concurrently in one process,
//! enforcing channel and peer-role separation exclusively via listener identity + kernel UID,
//! with separate lane/founder connection pools so lane traffic can never starve founder traffic.

mod lane_auth;
mod observability;
mod watch_events;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_github::{GitHubClient, GitHubError, RequestOptions, SecretString};
use foreman_host_config::roles::RolesError;
use foreman_ipc::transcript::TranscriptDir;
use foreman_ipc::{
    BoundUnixSocket, BoxFuture as IpcBoxFuture, CapabilityVerifier, IpcError, PeerCredentials,
    RevocationPolicy, RpcAction, RpcConnection, RpcHandler, ServerShutdown, UnixRpcDaemonServer,
    UnixRpcServerConfig, bind_unix_socket,
};
use foreman_protocol::sidecar_watch::SidecarChange;
use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES, PeerRole, RestartAck,
    RpcError, RpcRequest, RpcResponse, parse_empty_params, validate_commit_sha,
};
use foreman_qa::baseline::{BaselineStore, SupersededBaseline};
use foreman_qa::pipeline::PinnedScreen;
use foreman_qa::{
    AssessmentRecorder, CaptureExecutor, CodeRoleJobState, DefaultFailure, DefaultOutcome,
    EvidenceVerification, GateChecksRequest, GateConclusion, GateEvaluationInput,
    PersistedEvidenceRequest, PipelineConfig, PublishEvidenceRequest, PublishReviewRequest,
    QaError, QaFinding, QaPipeline, QaReviewAuthorPin, QaReviewSummary, QaStatusInput,
    QaStatusProjection, QaVerdict, SanitizedDetail, VisionAssessor,
    blocking_findings_to_review_entries, evaluate_qa_gate, evaluate_qa_status,
    fetch_gate_checks_with, list_pr_reviews_paginated, map_verdict_to_store, plan_evidence_images,
    publish_evidence_images_with, publish_pr_review, publish_qa_gate_check, sha256_hex,
    verify_persisted_evidence_readback_with,
};
use foreman_runtime::WeakLockMap;
use foreman_store::{
    QaClassification, QaRunRecord, QaRunStage, Store, StoreResult, interrupt_qa_assessments_on,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::broker::{BrokerClientError, BrokerToken, QaBrokerClient};
use crate::config::QadConfig;
use crate::diag_client::DIAG_CAPACITY_WAIT;
use crate::peer::{Clock, PeerAuthenticator, QaChannel, is_peer_allowed_on_channel};
use crate::rpc::{
    AssessParams, AssessmentTarget, CancelTarget, ERR_BROKER_ERROR, ERR_CANCELLED, ERR_FORBIDDEN,
    ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_NOT_FOUND, ERR_QA_ERROR,
    ERR_RATE_LIMITED, ERR_SHUTTING_DOWN, ERR_STORE_ERROR, ERR_UNKNOWN_OP, GateParams,
    PublishParams, QaOp, StatusParams, is_op_allowed_on_channel, parse_assess_params,
    parse_cancel_params, parse_gate_params, parse_publish_params_with_policy, parse_status_params,
};
use crate::vision_backend::{VisionBackend, VisionSelection, sweep_orphaned_vision_dirs_in};
use lane_auth::{Caller, PullTarget, VerifiedPulls};
use observability::conclusion;
use watch_events::{QaSubject, QaWatch, assessment_change, gate_change};

const DEFAULT_MAX_LANE_CONNS: usize = 48;
const DEFAULT_MAX_FOUNDER_CONNS: usize = 16;
const DEFAULT_MAX_CONNS_PER_UID: usize = 16;
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(30);
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QadServerLimits {
    pub max_lane_connections: usize,
    pub max_founder_connections: usize,
    pub max_connections_per_uid: usize,
}

impl Default for QadServerLimits {
    fn default() -> Self {
        Self {
            max_lane_connections: DEFAULT_MAX_LANE_CONNS,
            max_founder_connections: DEFAULT_MAX_FOUNDER_CONNS,
            max_connections_per_uid: DEFAULT_MAX_CONNS_PER_UID,
        }
    }
}

/// Outcome of [`QadService::recover_on_startup`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QadStartupRecovery {
    pub recovered_pr_checks: usize,
    pub recovered_qa_runs: usize,
    pub interrupted_assessments: usize,
    pub swept_vision_dirs: usize,
}

struct ActiveQaTask {
    repo: String,
    pr: u64,
    target: AssessmentTarget,
    head: String,
    base: String,
    cancel_tx: watch::Sender<Option<String>>,
}

struct ActiveQaGuard<'a> {
    map: &'a Mutex<HashMap<String, ActiveQaTask>>,
    run_id: String,
}

impl Drop for ActiveQaGuard<'_> {
    fn drop(&mut self) {
        self.map
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.run_id);
    }
}

pub enum QaAssessor {
    Harness(VisionBackend),
    Injected(Arc<dyn VisionAssessor>),
}

impl QaAssessor {
    fn for_pull(
        &self,
        pull: (&str, u64),
        selection: VisionSelection,
        cancel: watch::Receiver<Option<String>>,
    ) -> Arc<dyn VisionAssessor> {
        match self {
            Self::Harness(backend) => backend.for_pull(pull, selection, cancel),
            Self::Injected(backend) => Arc::clone(backend),
        }
    }
}

pub struct QadDependencies {
    pub broker: Arc<dyn QaBrokerClient>,
    pub github: Arc<GitHubClient>,
    pub executor: Arc<dyn CaptureExecutor>,
    pub assessor: QaAssessor,
    pub clock: Arc<dyn Clock>,
}

enum AssessmentOutcome {
    AlreadyAssessed,
    Pull(QaVerdict),
    Default(DefaultOutcome),
}

impl AssessmentOutcome {
    const fn verdict(&self) -> Option<QaVerdict> {
        match self {
            Self::AlreadyAssessed => None,
            Self::Pull(verdict) => Some(*verdict),
            Self::Default(outcome) => Some(outcome.verdict()),
        }
    }
}

pub struct QadService {
    config: Arc<QadConfig>,
    limits: QadServerLimits,
    store: Store,
    broker: Arc<dyn QaBrokerClient>,
    capabilities: CapabilityVerifier,
    verified_pulls: Mutex<VerifiedPulls>,
    github: Arc<GitHubClient>,
    executor: Arc<dyn CaptureExecutor>,
    assessor: QaAssessor,
    clock: Arc<dyn Clock>,
    started_at: i64,
    active_tasks: Mutex<HashMap<String, ActiveQaTask>>,
    gate_locks: WeakLockMap<(String, String)>,
    transcripts: Arc<TranscriptDir>,
    watch_events: QaWatch,
    shutting_down: AtomicBool,
}

impl QadService {
    pub fn new(config: QadConfig, store: Store, deps: QadDependencies) -> Self {
        let started_at = deps.clock.now_unix();
        let capabilities = CapabilityVerifier::new(
            deps.broker.clone(),
            Arc::clone(&deps.clock),
            RevocationPolicy::AskBroker,
        );
        let transcripts = config.state_db_path.with_file_name("transcripts");
        Self {
            transcripts: Arc::new(TranscriptDir::new(transcripts)),
            config: Arc::new(config),
            limits: QadServerLimits::default(),
            store,
            broker: deps.broker,
            capabilities,
            verified_pulls: Mutex::default(),
            github: deps.github,
            executor: deps.executor,
            assessor: deps.assessor,
            clock: deps.clock,
            started_at,
            active_tasks: Mutex::new(HashMap::new()),
            gate_locks: WeakLockMap::new(128),
            watch_events: QaWatch::default(),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn with_limits(mut self, limits: QadServerLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Runs startup crash recovery before accepting RPCs:
    /// - Transitions `pr_checks` rows stuck in `state = 'running'` to `interrupted`/`failure`
    ///   so subsequent `claim_pr_check` calls can proceed instead of returning `AlreadyRunning`.
    /// - Marks non-terminal `qa_runs` rows as `failed`/`inconclusive` with `ended_at = now`.
    /// - Ends running assessments and their unfinished screens as `interrupted`.
    /// - Sweeps orphaned `foreman-qa-vision-*` temporary directories owned by this user.
    pub async fn recover_on_startup(&self) -> StoreResult<QadStartupRecovery> {
        let now = self.clock.now_unix();
        let (recovered_pr_checks, recovered_qa_runs, interrupted_assessments) = self
            .store
            .write_tx(move |tx| {
                let pr_checks = tx.execute(
                    "UPDATE pr_checks \
                     SET state = 'interrupted', conclusion = 'failure', verified = 0, \
                         reasons_json = '[\"daemon_restarted\"]', ended_at = COALESCE(ended_at, ?1) \
                     WHERE state = 'running'",
                    [now],
                )?;
                let qa_runs = tx.execute(
                    "UPDATE qa_runs \
                     SET stage = 'failed', verdict = 'inconclusive', ended_at = COALESCE(ended_at, ?1) \
                     WHERE stage NOT IN ('done', 'failed', 'blocked')",
                    [now],
                )?;
                Ok((pr_checks, qa_runs, interrupt_qa_assessments_on(tx)?))
            })
            .await?;
        let swept_vision_dirs =
            sweep_orphaned_vision_dirs_in(self.config.vision_tmp_dir.clone()).await;
        Ok(QadStartupRecovery {
            recovered_pr_checks,
            recovered_qa_runs,
            interrupted_assessments,
            swept_vision_dirs,
        })
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let cancels: Vec<_> = {
            let g = self.active_tasks.lock().unwrap_or_else(|p| p.into_inner());
            g.values().map(|t| t.cancel_tx.clone()).collect()
        };
        for tx in cancels {
            let _ = tx.send(Some("foreman-qad shutting down".to_owned()));
        }
    }

    pub async fn handle_request(
        &self,
        ch: QaChannel,
        role: Option<PeerRole>,
        req: RpcRequest,
    ) -> RpcResponse {
        let id = req.id;
        match self.dispatch(ch, role, req).await {
            Ok(v) => RpcResponse::ok(id, v),
            Err(e) => RpcResponse::err(id, e),
        }
    }

    async fn dispatch(
        &self,
        ch: QaChannel,
        role: Option<PeerRole>,
        req: RpcRequest,
    ) -> Result<Value, RpcError> {
        let op = authorize_request(ch, role, &req)?;
        if self.shutting_down.load(Ordering::SeqCst)
            && matches!(
                op,
                QaOp::Assess | QaOp::Publish | QaOp::Gate | QaOp::RevokeNonUiGate
            )
        {
            return Err(rpc_err(ERR_SHUTTING_DOWN, "foreman-qad is shutting down"));
        }
        match op {
            QaOp::Ping => self.ping(ch, req.params).await,
            QaOp::Restart => Ok(json!(RestartAck::authorize(role, op.as_str(), req.params)?)),
            QaOp::Assess => self.handle_assess(req.params).await,
            QaOp::Cancel => self.handle_cancel(req.params),
            QaOp::Publish => self.handle_publish(ch, role, req.params).await,
            QaOp::Gate => self.handle_gate(role, req.params).await,
            QaOp::RevokeNonUiGate => self.revoke_non_ui_gate(req.params).await,
            QaOp::Status => self.handle_status(role, req.params).await,
            QaOp::WatchEvents => {
                parse_empty_params(req.params, op.as_str())?;
                self.watch_events.snapshot()
            }
            QaOp::ListAssessments | QaOp::AssessmentDetail | QaOp::Transcript => {
                self.read_history(op, req.params).await
            }
        }
    }

    async fn resolve_vision(&self) -> Result<Result<VisionSelection, RolesError>, RpcError> {
        let config = Arc::clone(&self.config);
        tokio::task::spawn_blocking(move || config.vision_selection())
            .await
            .map_err(|error| rpc_err(ERR_INTERNAL, error.to_string()))
    }

    async fn ping(&self, channel: QaChannel, params: Value) -> Result<Value, RpcError> {
        parse_empty_params(params, "qa.ping")?;
        let (selection, roles_error) = match self.resolve_vision().await? {
            Ok(selection) => (Some(selection), None),
            Err(error) => (None, Some(error)),
        };
        let roles_state = roles_error.as_ref().map_or("ok", RolesError::file_state);
        let user = self.config.qa_user.as_deref().unwrap_or("vulcan-qa");
        let uptime = self.clock.now_unix().saturating_sub(self.started_at).max(0);
        let mut status = json!({
            "status": "ok", "channel": channel.as_str(), "user": user,
            "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(), "uptime_secs": uptime,
            "restart_supported": channel == QaChannel::Founder,
            "backend": selection.as_ref().map(|selection| selection.backend),
            "model": selection.as_ref().map(|selection| &selection.model),
            "effort": selection.and_then(|selection| selection.effort),
            "roles_file": {
                "path": self.config.roles_path.display().to_string(),
                "state": roles_state,
                "error": roles_error.map(|error| error.to_string()),
            },
            "leftover_role_keys": self.config.leftover_role_keys,
        });
        if channel == QaChannel::Founder {
            status["app_identities"] = json!(self.config.app_identities);
        }
        Ok(status)
    }

    async fn load_runs(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> Result<Vec<QaRunRecord>, RpcError> {
        self.store
            .list_qa_runs_for_pr_head(repo, pr, head)
            .await
            .map_err(map_store)
    }

    async fn handle_assess(&self, params: Value) -> Result<Value, RpcError> {
        let input = tokio::task::spawn_blocking(move || parse_assess_params(params))
            .await
            .map_err(|error| rpc_err(ERR_INTERNAL, error.to_string()))??;
        let task_id = input
            .run_id
            .clone()
            .unwrap_or_else(|| format!("qa-assess-{}", Uuid::new_v4()));
        let (cancel_tx, mut cancel_rx) = watch::channel(None);
        let subject = QaSubject {
            repo: input.repo.clone(),
            pr: input.pr,
            head_sha: input.head_sha.clone(),
            target: input.target,
            run_id: input.run_id.clone(),
        };
        let active_guard =
            self.register_assessment(task_id.clone(), &subject, &input.base_sha, cancel_tx)?;
        let started_at_ms = self.now_ms();
        let resolution = self.resolve_vision().await?;
        let recorder = self
            .begin_assessment(&input, task_id, (resolution.as_ref().ok(), started_at_ms))
            .await?;

        let cancel = cancel_rx.clone();
        let assess = async {
            let resolution =
                resolution.map_err(|error| rpc_err(ERR_QA_ERROR, error.to_string()))?;
            self.assess(input, &subject, cancel, (resolution, &recorder))
                .await
        };
        let result = tokio::select! {
            biased;
            cancelled = cancel_rx.wait_for(Option::is_some) => {
                let reason = cancelled.ok().and_then(|reason| reason.clone());
                Err(rpc_err(ERR_CANCELLED, reason.unwrap_or_else(|| "qa assessment cancelled".to_owned())))
            }
            result = Box::pin(assess) => result,
        };
        recorder.finish(conclusion(&result)).await;
        let change = assessment_change(&result);
        let assessed_pull = is_assessed_pull(&result);
        let (response, default) = match result {
            Ok((response, AssessmentOutcome::Default(outcome))) => (Ok(response), Some(outcome)),
            result => (result.map(|(response, _)| response), None),
        };
        if let Some(change) = change {
            self.watch_events
                .record(&subject, change, self.clock.now_unix(), default);
        }
        drop(active_guard);
        if assessed_pull {
            self.prune_baselines(&subject.repo).await;
        }
        response
    }

    async fn prune_baselines(&self, repo: &str) {
        if let Err(error) = self.prune_superseded_baselines(repo).await {
            tracing::warn!(
                repo, code = %error.code, error = %error.message,
                "could not prune Visual QA baselines"
            );
        }
    }

    async fn prune_superseded_baselines(&self, repo: &str) -> Result<(), RpcError> {
        let baselines = BaselineStore::new(self.store.clone());
        let now = self.clock.now_unix();
        let candidates = baselines.superseded(repo, now).await.map_err(map_qa)?;
        if candidates.is_empty() {
            return Ok(());
        }
        let head = self.default_head(repo).await?;
        let mut candidates = baselines.superseded(repo, now).await.map_err(map_qa)?;
        candidates.retain(|group| {
            group.key().base_sha != head && self.remove_unused_baseline_file(group)
        });
        if candidates.is_empty() {
            return Ok(());
        }
        baselines.delete_rows(candidates).await.map_err(map_qa)
    }

    /// Reports whether the group's file is gone. The `active_tasks` lock keeps its base commit
    /// from coming into use between the check and the unlink.
    fn remove_unused_baseline_file(&self, group: &SupersededBaseline) -> bool {
        let key = group.key();
        let removal = {
            let active = self.active_tasks.lock().unwrap_or_else(|p| p.into_inner());
            if active
                .values()
                .any(|task| task.repo == key.repo && task.base == key.base_sha)
            {
                return false;
            }
            self.config
                .baselines_dir
                .as_deref()
                .map_or(Ok(()), |root| BaselineStore::remove_file(root, group))
        };
        if let Err(error) = &removal {
            tracing::warn!(
                repo = %key.repo, base_sha = %key.base_sha, scenario_id = %key.scenario_id,
                viewport_key = %key.viewport_key, %error,
                "could not remove a superseded Visual QA baseline"
            );
        }
        removal.is_ok()
    }

    async fn default_head(&self, repo: &str) -> Result<String, RpcError> {
        let qa = self.broker.qa_token(repo).await.map_err(map_broker)?;
        let commits: Value = self
            .github
            .get(
                &qa.token,
                &format!("/repos/{repo}/commits?per_page=1"),
                RequestOptions::default(),
            )
            .await
            .map_err(|error| map_qa(error.into()))?;
        commits[0]["sha"]
            .as_str()
            .and_then(validate_commit_sha)
            .ok_or_else(|| rpc_err(ERR_GITHUB_ERROR, "default branch has no head commit"))
    }

    fn register_assessment(
        &self,
        run_id: String,
        subject: &QaSubject,
        base: &str,
        cancel_tx: watch::Sender<Option<String>>,
    ) -> Result<ActiveQaGuard<'_>, RpcError> {
        let mut active = self.active_tasks.lock().unwrap_or_else(|p| p.into_inner());
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(rpc_err(ERR_SHUTTING_DOWN, "qa daemon is shutting down"));
        }
        if active.contains_key(&run_id)
            || (subject.run_id.is_some()
                && active.values().any(|task| {
                    task.repo == subject.repo
                        && task.pr == subject.pr
                        && task.target == subject.target
                        && task.head == subject.head_sha
                        && task.base == base
                        && task.cancel_tx.borrow().is_none()
                }))
        {
            return Err(rpc_err(
                ERR_CONCURRENCY_LIMIT,
                "an assessment for this target is active",
            ));
        }
        active.insert(
            run_id.clone(),
            ActiveQaTask {
                repo: subject.repo.clone(),
                pr: subject.pr,
                target: subject.target,
                head: subject.head_sha.clone(),
                base: base.to_owned(),
                cancel_tx,
            },
        );
        Ok(ActiveQaGuard {
            map: &self.active_tasks,
            run_id,
        })
    }

    async fn assess(
        &self,
        input: AssessParams<PinnedScreen>,
        subject: &QaSubject,
        cancel: watch::Receiver<Option<String>>,
        (resolution, recorder): (VisionSelection, &Arc<AssessmentRecorder>),
    ) -> Result<(Value, AssessmentOutcome), RpcError> {
        let qa = self
            .broker
            .qa_token(&input.repo)
            .await
            .map_err(map_broker)?;
        recorder.protect([&qa.token]);
        if input.target == AssessmentTarget::DefaultBranch || input.run_id.is_some() {
            self.verify_assessment_revision(&input, &qa.token).await?;
        }
        if input.target == AssessmentTarget::Pull
            && input.run_id.is_some()
            && self.has_completed_assessment(&input).await?
        {
            let revision = GateParams {
                repo: input.repo,
                pr: input.pr,
                head_sha: input.head_sha,
                base_sha: input.base_sha,
                evidence_commit: None,
            };
            self.reconcile_gate(&Caller::Founder, revision, &qa).await?;
            return Ok((
                json!({"already_assessed": true}),
                AssessmentOutcome::AlreadyAssessed,
            ));
        }
        let pipe = QaPipeline::new(
            self.store.clone(),
            Arc::clone(&self.github),
            Arc::clone(&self.executor),
            self.assessor
                .for_pull((&input.repo, input.pr), resolution, cancel),
        )
        .with_recorder(Arc::clone(recorder));
        let config = self.pipeline_config(&input, &qa);
        self.watch_events.record(
            subject,
            SidecarChange::Started {
                pid: std::process::id(),
            },
            config.now_unix,
            None,
        );
        if input.target == AssessmentTarget::DefaultBranch {
            let outcome =
                assess_default(&pipe, &config, &qa.token, input.screens, &self.assessor).await?;
            return Ok((
                json!({"verdict": outcome.verdict()}),
                AssessmentOutcome::Default(outcome),
            ));
        }
        let ev = self
            .broker
            .qa_evidence_token(&config.evidence_repo)
            .await
            .map_err(map_broker)?;
        recorder.protect([&ev.token]);
        let published = pipe
            .run_pinned(&config, &qa.token, &ev.token, input.screens)
            .await;
        let target = PullTarget::new(&config.repo, config.pr, &config.head_sha);
        self.observe_publication(target, &published);
        let (summary, gate) = published.map_err(map_qa)?;
        if matches!(
            gate.conclusion,
            GateConclusion::Failure | GateConclusion::ActionRequired
        ) {
            self.watch_events
                .record(subject, gate_change(&gate), self.clock.now_unix(), None);
        }
        let verdict = summary.verdict;
        Ok((
            serde_json::to_value(summary)
                .map_err(|error| rpc_err(ERR_INTERNAL, error.to_string()))?,
            AssessmentOutcome::Pull(verdict),
        ))
    }

    fn pipeline_config(
        &self,
        input: &AssessParams<PinnedScreen>,
        qa: &BrokerToken,
    ) -> PipelineConfig {
        PipelineConfig {
            repo: input.repo.clone(),
            pr: input.pr,
            head_sha: input.head_sha.clone(),
            base_sha: input.base_sha.clone(),
            dep_manifest_hash: input.dep_manifest_hash.clone(),
            recipe_revision: input.recipe_revision.clone(),
            policy_digest: input.policy_digest.clone(),
            evidence_repo: self.config.evidence_repo.clone(),
            app_identities: self.config.app_identities,
            qa_app_slug: qa
                .app_slug_for(self.config.app_identities.qa_app_id)
                .map(str::to_owned),
            capture_concurrency: self.config.capture_concurrency,
            vision_concurrency: self.config.vision_concurrency,
            upload_concurrency: self.config.upload_concurrency,
            now_unix: self.clock.now_unix(),
            baselines_dir: self.config.baselines_dir.clone(),
        }
    }

    async fn has_completed_assessment(
        &self,
        input: &AssessParams<PinnedScreen>,
    ) -> Result<bool, RpcError> {
        let obligations = self
            .store
            .list_qa_obligations(&input.repo, input.pr, &input.head_sha)
            .await
            .map_err(map_store)?;
        Ok(input.screens.iter().all(|screen| {
            obligations.iter().any(|item| {
                item.classification == QaClassification::Ui
                    && item.base_sha == input.base_sha
                    && item.policy_digest == input.policy_digest
                    && item.review_id == screen.spec.review_id
            })
        }))
    }

    async fn verify_assessment_revision(
        &self,
        input: &AssessParams<PinnedScreen>,
        token: &SecretString,
    ) -> Result<(), RpcError> {
        let live = self.live_pull(&input.repo, input.pr, token).await?;
        let matches =
            |value: &Value, sha: &str| value.as_str().is_some_and(|s| s.eq_ignore_ascii_case(sha));
        let current = match input.target {
            AssessmentTarget::Pull => {
                live["state"] == "open"
                    && matches(&live["head"]["sha"], &input.head_sha)
                    && matches(&live["base"]["sha"], &input.base_sha)
                    && matches(&live["head"]["repo"]["full_name"], &input.repo)
            }
            AssessmentTarget::DefaultBranch => {
                live["merged"] == true && matches(&live["merge_commit_sha"], &input.head_sha)
            }
        };
        if current && targets_default(&live) {
            return Ok(());
        }
        Err(rpc_err(
            ERR_CANCELLED,
            "Visual QA revision is no longer current",
        ))
    }

    fn handle_cancel(&self, params: Value) -> Result<Value, RpcError> {
        let (target, reason) = parse_cancel_params(params)?;
        let reason_str = reason.unwrap_or_else(|| "qa task cancelled by caller".to_owned());
        let matched: Vec<(String, watch::Sender<Option<String>>)> = {
            let g = self.active_tasks.lock().unwrap_or_else(|p| p.into_inner());
            g.iter()
                .filter(|(rid, task)| match &target {
                    CancelTarget::JobId(want) => rid.as_str() == want.as_str(),
                    CancelTarget::RepoPr {
                        repo,
                        pr_number: pr,
                    } => {
                        task.target == AssessmentTarget::Pull
                            && task.repo == *repo
                            && task.pr == *pr
                    }
                })
                .map(|(rid, task)| (rid.clone(), task.cancel_tx.clone()))
                .collect()
        };
        let mut cancelled_runs = Vec::with_capacity(matched.len());
        for (rid, tx) in matched {
            let _ = tx.send(Some(reason_str.clone()));
            cancelled_runs.push(rid);
        }
        let count = cancelled_runs.len();
        match target {
            CancelTarget::JobId(run_id) => Ok(json!({
                "run_id": run_id,
                "cancelled": count > 0,
                "cancelled_runs": cancelled_runs,
                "count": count,
            })),
            CancelTarget::RepoPr {
                repo,
                pr_number: pr,
            } => Ok(json!({
                "repo": repo,
                "pr": pr,
                "cancelled": count > 0,
                "cancelled_runs": cancelled_runs,
                "count": count,
            })),
        }
    }

    async fn handle_publish(
        &self,
        ch: QaChannel,
        role: Option<PeerRole>,
        mut params: Value,
    ) -> Result<Value, RpcError> {
        let caller = self.authenticate(role, &mut params).await?;
        let allow_images = ch == QaChannel::Founder && matches!(role, Some(PeerRole::Founder));
        let i = tokio::task::spawn_blocking(move || {
            parse_publish_params_with_policy(params, allow_images)
        })
        .await
        .map_err(|error| rpc_err(ERR_INTERNAL, error.to_string()))??;
        let qa = self.broker.qa_token(&i.repo).await.map_err(map_broker)?;
        let target = PullTarget::new(&i.repo, i.pr, &i.head_sha);
        self.authorize_pull(&caller, target, &qa.token).await?;
        let (findings, verified_ev_commit) = if !allow_images {
            self.assessed_evidence(&i).await?
        } else {
            (i.findings, i.evidence_commit)
        };

        let planned = if !i.images.is_empty() {
            Some(plan_evidence_images(&i.images).map_err(map_qa)?)
        } else {
            None
        };

        let (evidence, commit) = if let Some(planned) = planned {
            let ev_repo = &self.config.evidence_repo;
            let ev = self
                .broker
                .qa_evidence_token(ev_repo)
                .await
                .map_err(map_broker)?;
            let up = Box::pin(publish_evidence_images_with(
                &self.github,
                &ev.token,
                PublishEvidenceRequest {
                    evidence_repo: ev_repo,
                    product_repo: &i.repo,
                    planned: &planned,
                    upload_concurrency: self.config.upload_concurrency,
                },
            ))
            .await
            .map_err(map_qa)?;
            if verified_ev_commit
                .as_ref()
                .is_some_and(|s| !s.eq_ignore_ascii_case(&up.commit))
            {
                return Err(rpc_err(
                    ERR_INVALID_PARAMS,
                    "evidence_commit conflicts with upload",
                ));
            }
            let c = up.commit.clone();
            (Some(up), Some(c))
        } else {
            (None, verified_ev_commit)
        };
        let qa_app_id = self.config.app_identities.qa_app_id;
        let req = PublishReviewRequest {
            repo: i.repo,
            pr: i.pr,
            head_sha: i.head_sha,
            qa_app_id,
            qa_app_slug: qa.app_slug_for(qa_app_id).map(str::to_owned),
            rounds: i.rounds,
            findings,
            evidence_commit: commit,
        };
        let published = publish_pr_review(&self.github, &qa.token, &req).await;
        let target = PullTarget::new(&req.repo, req.pr, &req.head_sha);
        self.observe_publication(target, &published);
        let review = published.map_err(map_qa)?;
        Ok(json!({ "evidence": evidence, "review": review }))
    }

    async fn assessed_evidence(
        &self,
        i: &PublishParams,
    ) -> Result<(Vec<foreman_qa::ReviewFindingEntry>, Option<String>), RpcError> {
        let missing_commit = || {
            rpc_err(
                ERR_FORBIDDEN,
                "daemon-persisted runs lack a single authoritative evidence_commit",
            )
        };
        let runs = self.load_runs(&i.repo, i.pr, &i.head_sha).await?;
        if runs.is_empty() {
            return Err(rpc_err(
                ERR_NOT_FOUND,
                "no daemon-assessed QA runs exist for PR head",
            ));
        }
        let mut matched = Vec::with_capacity(i.rounds.len());
        for round in &i.rounds {
            let want_v = map_verdict_to_store(round.verdict);
            let run = runs
                .iter()
                .find(|r| {
                    r.review_id == round.review_id
                        && r.run_name == round.run
                        && is_assessed_stage(r.stage)
                        && r.verdict == Some(want_v)
                        && r.result_json
                            .as_deref()
                            .is_some_and(|rj| sha256_hex(rj.as_bytes()) == round.receipt_sha256)
                })
                .ok_or_else(|| {
                    rpc_err(
                        ERR_FORBIDDEN,
                        format!(
                            "round {}:{} does not match any daemon-persisted QA run",
                            round.review_id, round.run
                        ),
                    )
                })?;
            matched.push(run);
        }
        let mut derived_findings = Vec::new();
        for r in &matched {
            let parsed: Vec<QaFinding> = serde_json::from_str(&r.findings_json).map_err(|e| {
                rpc_err(
                    ERR_STORE_ERROR,
                    format!("corrupt findings_json for {}: {e}", r.run_id),
                )
            })?;
            derived_findings.extend(blocking_findings_to_review_entries(&parsed));
        }
        let persisted_commits: BTreeSet<&str> = matched
            .iter()
            .filter_map(|r| r.evidence_commit.as_deref())
            .collect();
        let (&authoritative, None) = (
            persisted_commits.first().ok_or_else(missing_commit)?,
            persisted_commits.iter().nth(1),
        ) else {
            return Err(missing_commit());
        };
        if let Some(ref c) = i.evidence_commit
            && !c.eq_ignore_ascii_case(authoritative)
        {
            return Err(rpc_err(
                ERR_FORBIDDEN,
                "evidence_commit does not match daemon-persisted run",
            ));
        }
        Ok((derived_findings, Some(authoritative.to_owned())))
    }

    async fn handle_gate(
        &self,
        role: Option<PeerRole>,
        mut params: Value,
    ) -> Result<Value, RpcError> {
        let caller = self.authenticate(role, &mut params).await?;
        let p = parse_gate_params(params)?;
        let qa = self.broker.qa_token(&p.repo).await.map_err(map_broker)?;
        let target = PullTarget::new(&p.repo, p.pr, &p.head_sha);
        self.authorize_pull(&caller, target, &qa.token).await?;
        self.reconcile_gate(&caller, p, &qa).await
    }

    async fn reconcile_gate(
        &self,
        caller: &Caller,
        p: GateParams,
        qa: &BrokerToken,
    ) -> Result<Value, RpcError> {
        let qa_token = &qa.token;
        let _guard = self
            .gate_locks
            .get((p.repo.to_ascii_lowercase(), p.head_sha.clone()))
            .lock_owned()
            .await;
        let ev_repo = &self.config.evidence_repo;
        let ids = self.config.app_identities;
        let checks = Box::pin(fetch_gate_checks_with(
            &self.github,
            qa_token,
            GateChecksRequest {
                repo: &p.repo,
                pr: p.pr,
                head_sha: &p.head_sha,
                identities: ids,
            },
        ))
        .await
        .map_err(map_qa)?;
        let no_review_evidence = checks
            .attestation
            .as_ref()
            .filter(|att| att.matches_head(ids.foreman_app_id, p.pr, &p.head_sha, &p.base_sha))
            .and_then(|att| match att.classification {
                QaClassification::NonUi => Some("not_required_non_ui"),
                QaClassification::Unknown => Some("not_required_unknown_classification"),
                QaClassification::Ui => None,
            });
        let (revs, ev) = if let Some(reason) = no_review_evidence {
            self.verify_gate_revision(&p, qa_token).await?;
            (
                Vec::new(),
                EvidenceVerification::Unverified {
                    reason: reason.into(),
                },
            )
        } else {
            let evidence = self.review_gate_evidence(&p, qa).await?;
            let target = PullTarget::new(&p.repo, p.pr, &p.head_sha);
            self.authorize_live_pull(caller, target, qa_token).await?;
            evidence
        };
        let eval = evaluate_qa_gate(&GateEvaluationInput {
            repo: p.repo.clone(),
            pr: p.pr,
            head_sha: p.head_sha.clone(),
            base_sha: p.base_sha.clone(),
            app_identities: ids,
            evidence_repo: ev_repo.clone(),
            attestation: checks.attestation,
            pair_review_check: checks.pair_review_check,
            qa_reviews: revs,
            evidence_verification: ev.clone(),
        })
        .map_err(map_qa)?;
        let gate_id = if let Some(id) = checks.gate_check_id
            && checks.gate_check.is_some_and(|check| {
                check.head_sha.eq_ignore_ascii_case(&eval.head_sha)
                    && check.conclusion == eval.conclusion
                    && check.reasons == eval.reasons
            }) {
            id
        } else {
            publish_qa_gate_check(&self.github, qa_token, &p.repo, &eval)
                .await
                .map_err(map_qa)?
        };
        if matches!(
            eval.conclusion,
            GateConclusion::Failure | GateConclusion::ActionRequired
        ) {
            let subject = QaSubject::pull(p.repo, p.pr, p.head_sha);
            self.watch_events
                .record(&subject, gate_change(&eval), self.clock.now_unix(), None);
        }
        Ok(json!({ "evaluation": eval, "gate_check_run_id": gate_id, "evidence_verification": ev }))
    }

    async fn verify_gate_revision(
        &self,
        p: &GateParams,
        token: &SecretString,
    ) -> Result<(), RpcError> {
        if self.is_live_default_pull(p, token).await? {
            Ok(())
        } else {
            Err(rpc_err(
                ERR_FORBIDDEN,
                "pull request revision changed during Visual QA evaluation",
            ))
        }
    }

    async fn is_live_default_pull(
        &self,
        p: &GateParams,
        token: &SecretString,
    ) -> Result<bool, RpcError> {
        let live = self.live_pull(&p.repo, p.pr, token).await?;
        let matches = |pointer, sha| {
            live.pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(sha))
        };
        Ok(live["state"] == "open"
            && matches("/head/sha", &p.head_sha)
            && matches("/base/sha", &p.base_sha)
            && targets_default(&live))
    }

    async fn live_pull(
        &self,
        repo: &str,
        pr: u64,
        token: &SecretString,
    ) -> Result<Value, RpcError> {
        let live: Value = self
            .github
            .get(
                token,
                &format!("/repos/{repo}/pulls/{pr}"),
                RequestOptions::default(),
            )
            .await
            .map_err(|error| map_qa(error.into()))?;
        if let Some(head) = live["head"]["sha"].as_str() {
            self.observe_head(repo, pr, head);
        }
        Ok(live)
    }

    async fn review_gate_evidence(
        &self,
        p: &GateParams,
        qa: &BrokerToken,
    ) -> Result<(Vec<QaReviewSummary>, EvidenceVerification), RpcError> {
        let evidence_repo = &self.config.evidence_repo;
        let qa_app_id = self.config.app_identities.qa_app_id;
        let rd = self
            .broker
            .qa_evidence_read_token(evidence_repo)
            .await
            .map_err(map_broker)?;
        let reviews = list_pr_reviews_paginated(
            &self.github,
            &qa.token,
            &p.repo,
            p.pr,
            QaReviewAuthorPin {
                app_id: qa_app_id,
                slug: qa.app_slug_for(qa_app_id),
            },
        )
        .await
        .map_err(map_qa)?;
        let evidence = Box::pin(verify_persisted_evidence_readback_with(
            &self.store,
            &self.github,
            &rd.token,
            PersistedEvidenceRequest {
                evidence_repo,
                repo: &p.repo,
                pr: p.pr,
                head_sha: &p.head_sha,
                qa_app_id,
                explicit_evidence_commit: p.evidence_commit.as_deref(),
                reviews: &reviews,
            },
        ))
        .await;
        Ok((reviews, evidence))
    }

    async fn revoke_non_ui_gate(&self, params: Value) -> Result<Value, RpcError> {
        let p = parse_gate_params(params)?;
        let _guard = self
            .gate_locks
            .get((p.repo.to_ascii_lowercase(), p.head_sha.clone()))
            .lock_owned()
            .await;
        let qa = self.broker.qa_token(&p.repo).await.map_err(map_broker)?;
        let ids = self.config.app_identities;
        let checks = fetch_gate_checks_with(
            &self.github,
            &qa.token,
            GateChecksRequest {
                repo: &p.repo,
                pr: p.pr,
                head_sha: &p.head_sha,
                identities: ids,
            },
        )
        .await
        .map_err(map_qa)?;
        let all_prs = self.is_live_default_pull(&p, &qa.token).await?;
        let mut first_id = None;
        for check in checks
            .latest_automatic_gate_runs
            .into_iter()
            .filter(|check| all_prs || check.pr == p.pr)
        {
            let evaluation = foreman_qa::GateEvaluation {
                external_id: format!("pair-qa-gate:v1:{}:{}", check.pr, p.head_sha),
                head_sha: p.head_sha.clone(),
                conclusion: GateConclusion::ActionRequired,
                reasons: vec!["visual_classification_changed".to_owned()],
            };
            foreman_qa::update_qa_gate_check(
                &self.github,
                &qa.token,
                &p.repo,
                check.id,
                &evaluation,
            )
            .await
            .map_err(map_qa)?;
            let subject = QaSubject::pull(p.repo.clone(), check.pr, p.head_sha.clone());
            self.watch_events.record(
                &subject,
                gate_change(&evaluation),
                self.clock.now_unix(),
                None,
            );
            first_id.get_or_insert(check.id);
        }
        Ok(json!({ "gate_check_run_id": first_id }))
    }

    async fn status_token(
        &self,
        caller: &Caller,
        p: &StatusParams,
    ) -> Result<Option<BrokerToken>, RpcError> {
        let qa = match self.broker.qa_token(&p.repo).await {
            Ok(token) => token,
            Err(error) if !p.visual_qa_required_check && error.is_qa_app_unconfigured() => {
                return Ok(None);
            }
            Err(error) => return Err(map_broker(error)),
        };
        let target = PullTarget::new(&p.repo, p.pr, &p.head_sha);
        self.authorize_pull(caller, target, &qa.token).await?;
        Ok(Some(qa))
    }

    async fn handle_status(
        &self,
        role: Option<PeerRole>,
        mut params: Value,
    ) -> Result<Value, RpcError> {
        let caller = self.authenticate(role, &mut params).await?;
        let p = parse_status_params(params)?;
        let token = self.status_token(&caller, &p).await?;
        let ids = self.config.app_identities;
        let (readable, att, pair_chk, gate, revs) = match &token {
            Some(qa) => match Box::pin(fetch_gate_checks_with(
                &self.github,
                &qa.token,
                GateChecksRequest {
                    repo: &p.repo,
                    pr: p.pr,
                    head_sha: &p.head_sha,
                    identities: ids,
                },
            ))
            .await
            {
                Ok(checks) => {
                    match list_pr_reviews_paginated(
                        &self.github,
                        &qa.token,
                        &p.repo,
                        p.pr,
                        QaReviewAuthorPin {
                            app_id: ids.qa_app_id,
                            slug: qa.app_slug_for(ids.qa_app_id),
                        },
                    )
                    .await
                    {
                        Ok(revs) => (
                            true,
                            checks.attestation,
                            checks.pair_review_check,
                            checks.gate_check,
                            revs,
                        ),
                        Err(_) => (false, None, checks.pair_review_check, None, Vec::new()),
                    }
                }
                Err(_) => (false, None, None, None, Vec::new()),
            },
            None => (false, None, None, None, Vec::new()),
        };
        let reviewer_approved = pair_chk
            .as_ref()
            .is_some_and(|c| c.is_approved_for(ids.reviewer_app_id, &p.head_sha));
        let code_job = match p.code_job {
            Some(job) => job.into_state(reviewer_approved),
            None => pair_chk.map_or(CodeRoleJobState::Missing, CodeRoleJobState::GitHubCheck),
        };
        let input = QaStatusInput {
            repo: p.repo,
            pr: p.pr,
            head_sha: p.head_sha,
            base_sha: p.base_sha,
            code_job,
            app_identities: Some(ids),
            ping_error: false,
            checks_readable: readable,
            visual_qa_required_check: p.visual_qa_required_check,
            attestation: att,
            gate_check: gate,
            qa_reviews: revs,
        };
        let proj = if token.is_none() {
            QaStatusProjection::for_unconfigured_app(input)
        } else {
            evaluate_qa_status(&input)
        };
        serde_json::to_value(proj).map_err(|e| rpc_err(ERR_INTERNAL, e.to_string()))
    }
}

async fn assess_default(
    pipe: &QaPipeline,
    config: &PipelineConfig,
    token: &SecretString,
    screens: Vec<PinnedScreen>,
    assessor: &QaAssessor,
) -> Result<DefaultOutcome, RpcError> {
    let vision_credentials = match assessor {
        QaAssessor::Harness(backend) => Some(backend.credential_values()),
        QaAssessor::Injected(_) => None,
    };
    let known: Arc<[SecretString]> = std::iter::once(token)
        .chain(
            screens
                .iter()
                .flat_map(|screen| screen.spec.private_contents.values()),
        )
        .chain(vision_credentials.into_iter().flatten())
        .cloned()
        .collect();
    let outcome = match pipe
        .assess_default(config, screens, Arc::clone(&known))
        .await
    {
        Ok(assessment) => DefaultOutcome::Assessed(assessment),
        Err(DefaultFailure { scenario, error }) => {
            let error = map_qa(*error);
            if !matches!(error.code.as_str(), ERR_QA_ERROR | ERR_INVALID_PARAMS) {
                return Err(error);
            }
            let detail = SanitizedDetail::new(&error.message, &known);
            tracing::warn!(
                repo = %config.repo, pr = config.pr, head = %config.head_sha,
                scenario = scenario.as_deref(), code = %error.code, error = %detail,
                "default-branch Visual QA was blocked"
            );
            DefaultOutcome::Blocked { scenario, detail }
        }
    };
    pipe.publish_default(token, config, &outcome)
        .await
        .map_err(map_qa)?;
    Ok(outcome)
}

fn targets_default(live: &Value) -> bool {
    live["base"]["ref"]
        .as_str()
        .is_some_and(|name| live["base"]["repo"]["default_branch"].as_str() == Some(name))
}

fn authorize_request(
    channel: QaChannel,
    role: Option<PeerRole>,
    req: &RpcRequest,
) -> Result<QaOp, RpcError> {
    if !is_peer_allowed_on_channel(channel, role) {
        return Err(rpc_err(
            ERR_FORBIDDEN,
            format!("unauthorized for {} channel", channel.as_str()),
        ));
    }
    let op_name = req.validate()?;
    let op = QaOp::parse(op_name)
        .ok_or_else(|| rpc_err(ERR_UNKNOWN_OP, format!("unknown op: {op_name}")))?;
    if !is_op_allowed_on_channel(channel, role, op) {
        tracing::warn!(
            channel = channel.as_str(),
            ?role,
            op = op.as_str(),
            "refused op"
        );
        return Err(rpc_err(
            ERR_FORBIDDEN,
            format!("{} forbidden on {} channel", op.as_str(), channel.as_str()),
        ));
    }
    Ok(op)
}

const fn is_assessed_pull(result: &Result<(Value, AssessmentOutcome), RpcError>) -> bool {
    matches!(result, Ok((_, AssessmentOutcome::Pull(_))))
}

const fn is_assessed_stage(stage: QaRunStage) -> bool {
    matches!(
        stage,
        QaRunStage::Publish
            | QaRunStage::Gate
            | QaRunStage::Done
            | QaRunStage::Failed
            | QaRunStage::Blocked
    )
}

fn rpc_err(code: &'static str, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg)
}
fn map_broker(e: BrokerClientError) -> RpcError {
    rpc_err(ERR_BROKER_ERROR, e.to_string())
}
fn map_store(e: impl std::fmt::Display) -> RpcError {
    rpc_err(ERR_STORE_ERROR, e.to_string())
}
fn map_qa(e: QaError) -> RpcError {
    if let QaError::GitHub(github) = &e
        && let GitHubError::RateLimited { retry_at, .. }
        | GitHubError::SecondaryRateLimited { retry_at, .. } = github.root_cause()
    {
        let reset = retry_at.timestamp() + i64::from(retry_at.timestamp_subsec_nanos() > 0);
        return RpcError::with_retry_at(ERR_RATE_LIMITED, e.to_string(), reset);
    }
    let code = match &e {
        QaError::InvalidInput {
            field: "finding_box",
            ..
        } => ERR_QA_ERROR,
        QaError::InvalidInput { .. }
        | QaError::InvalidEvidenceRepo(_)
        | QaError::AppIdentityCollision(_) => ERR_INVALID_PARAMS,
        QaError::GitHub(_) => ERR_GITHUB_ERROR,
        QaError::Store(_) => ERR_STORE_ERROR,
        QaError::Capture(reason) if reason == DIAG_CAPACITY_WAIT => ERR_CONCURRENCY_LIMIT,
        _ => ERR_QA_ERROR,
    };
    rpc_err(code, e.to_string())
}

struct QadChannelHandler {
    channel: QaChannel,
    service: Arc<QadService>,
}

impl RpcHandler for QadChannelHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        let role = self.service.config.uid_map.resolve(peer.uid);
        if is_peer_allowed_on_channel(self.channel, role) {
            Ok(())
        } else {
            tracing::warn!(
                channel = self.channel.as_str(),
                uid = peer.uid,
                ?role,
                "unauthorized peer"
            );
            Err(rpc_err(
                ERR_FORBIDDEN,
                format!("unauthorized for {} channel", self.channel.as_str()),
            ))
        }
    }

    fn on_shutdown(&self) {
        self.service.begin_shutdown();
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        _conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        let role = self.service.config.uid_map.resolve(peer.uid);
        let restart = req.op() == Some(QaOp::Restart.as_str());
        Box::pin(async move {
            let response = self.service.handle_request(self.channel, role, req).await;
            RpcAction::respond_to(restart, response)
        })
    }
}

/// Dual-socket Unix domain server binding `qa-lane.sock` and `qa-founder.sock` concurrently
/// with isolated connection pools per channel, backed by `foreman_ipc::server`.
pub struct QadServer {
    lane: UnixRpcDaemonServer,
    founder: UnixRpcDaemonServer,
    service: Arc<QadService>,
    authenticator: Arc<dyn PeerAuthenticator>,
}

impl QadServer {
    pub fn bind(
        lane: impl Into<PathBuf>,
        founder: impl Into<PathBuf>,
        service: Arc<QadService>,
        auth: Arc<dyn PeerAuthenticator>,
        mode: u32,
    ) -> Result<Self, IpcError> {
        let (lane, founder) = Self::bind_sockets(lane.into(), founder.into(), mode)?;
        Ok(Self::from_bound(lane, founder, service, auth))
    }

    pub fn bind_sockets(
        lp: PathBuf,
        fp: PathBuf,
        mode: u32,
    ) -> Result<(BoundUnixSocket, BoundUnixSocket), IpcError> {
        if lp == fp {
            return Err(IpcError::UnsafePath {
                path: fp,
                reason: "lane and founder sockets must be distinct",
            });
        }
        Ok((
            bind_unix_socket(&lp, mode, None, Some(0o755))?,
            bind_unix_socket(&fp, mode, None, Some(0o755))?,
        ))
    }

    pub fn from_bound(
        lane_bound: BoundUnixSocket,
        founder_bound: BoundUnixSocket,
        service: Arc<QadService>,
        authenticator: Arc<dyn PeerAuthenticator>,
    ) -> Self {
        let lim = service.limits;
        let base_cfg = UnixRpcServerConfig {
            max_connections_per_uid: lim.max_connections_per_uid.max(1),
            max_request_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
            max_response_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
            read_timeout: FRAME_IO_TIMEOUT,
            write_timeout: FRAME_IO_TIMEOUT,
            shutdown_grace: GRACEFUL_DRAIN_TIMEOUT,
            accept_error_backoff: Duration::from_millis(50),
            ..UnixRpcServerConfig::default()
        };
        let lane_cfg = UnixRpcServerConfig {
            max_connections: lim.max_lane_connections.max(1),
            max_request_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            ..base_cfg
        };
        let founder_cfg = UnixRpcServerConfig {
            max_connections: lim.max_founder_connections.max(1),
            ..base_cfg
        };
        Self {
            lane: UnixRpcDaemonServer::new(lane_bound, lane_cfg),
            founder: UnixRpcDaemonServer::new(founder_bound, founder_cfg),
            service,
            authenticator,
        }
    }

    pub async fn serve(self, shutdown: impl Into<ServerShutdown>) -> Result<(), IpcError> {
        let shutdown = shutdown.into();
        let serve = |server: UnixRpcDaemonServer, channel| {
            let handler = Arc::new(QadChannelHandler {
                channel,
                service: Arc::clone(&self.service),
            });
            let auth = Arc::clone(&self.authenticator);
            let shutdown = shutdown.clone();
            async move {
                let result = server
                    .serve_with_authenticator(handler, auth, shutdown.clone())
                    .await;
                shutdown.trigger();
                result
            }
        };

        let (lane, founder) = tokio::join!(
            serve(self.lane, QaChannel::Lane),
            serve(self.founder, QaChannel::Founder),
        );
        lane.and(founder)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use foreman_github::{GitHubError, Priority, RateLimitBucket, RateLimitReason};
    use foreman_qa::{PixelBox, QaError, RgbaImage, mark_findings};

    use super::map_qa;
    use crate::rpc::{ERR_GITHUB_ERROR, ERR_INVALID_PARAMS, ERR_QA_ERROR, ERR_RATE_LIMITED};

    #[test]
    fn only_quota_errors_carry_the_second_by_which_github_has_reset() {
        let reset = |millis| chrono::DateTime::from_timestamp_millis(millis).unwrap();
        let secondary = || GitHubError::SecondaryRateLimited {
            bucket: RateLimitBucket::Core,
            retry_after: Duration::from_secs(90),
            retry_at: reset(1_700_000_000_001),
        };
        let primary = GitHubError::RateLimited {
            bucket: RateLimitBucket::Graphql,
            priority: Priority::Normal,
            retry_at: reset(1_700_000_000_000),
            reason: RateLimitReason::PrimaryExhausted,
        };
        let unavailable = GitHubError::Api {
            status: 503,
            message: String::new(),
            body: None,
        };
        for (error, code, retry_at) in [
            (primary, ERR_RATE_LIMITED, Some(1_700_000_000)),
            (secondary(), ERR_RATE_LIMITED, Some(1_700_000_001)),
            (
                GitHubError::Shared(Arc::new(secondary())),
                ERR_RATE_LIMITED,
                Some(1_700_000_001),
            ),
            (unavailable, ERR_GITHUB_ERROR, None),
        ] {
            let mapped = map_qa(error.into());
            assert_eq!((mapped.code.as_str(), mapped.retry_at), (code, retry_at));
        }
    }

    #[test]
    fn vision_finding_and_request_errors_receive_distinct_rpc_codes() {
        let image = RgbaImage::new(1, 1, vec![0; 4]).unwrap();
        let outside_image = PixelBox {
            x: 1,
            y: 0,
            width: 1,
            height: 1,
        };
        let finding_error = mark_findings(&image, &[outside_image]).unwrap_err();
        assert_eq!(map_qa(finding_error).code, ERR_QA_ERROR);

        let request_error = QaError::InvalidInput {
            field: "screens",
            detail: String::new(),
        };
        assert_eq!(map_qa(request_error).code, ERR_INVALID_PARAMS);
    }
}
