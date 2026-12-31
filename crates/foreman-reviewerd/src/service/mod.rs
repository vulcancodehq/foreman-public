mod discuss_flow;
pub(crate) mod github_ops;
mod job_lifecycle;
mod job_status;
mod lane_auth;
mod merge_plan;
mod observability;
mod panel_owner;
mod publication;
#[path = "../replies.rs"]
mod replies;
mod review_panel;
mod review_track;
mod rpc_server;
mod telemetry;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use foreman_git::ConflictOracle;
use foreman_github::GitHubClient;
use foreman_ipc::transcript::{TranscriptDir, TranscriptScope};
use foreman_ipc::{CapabilityVerifier, RevocationPolicy};
use foreman_protocol::{PeerRole, RestartAck, RpcError, RpcRequest, RpcResponse};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use self::job_lifecycle::JobFailure;
use self::lane_auth::{Caller, VerifiedPulls};
use self::observability::founder_only;
use self::panel_owner::PanelLocks;
use crate::backend::{
    BackendError, ReviewBackend, ReviewBackendOutput, ReviewBackendRequest,
    sensitive_credential_values,
};
use crate::broker::ReviewerBrokerClient;
use crate::config::ReviewerConfig;
use crate::peer::{Clock, SystemClock, is_peer_role_allowed};
use crate::rpc::{ERR_BACKEND_ERROR, ERR_FORBIDDEN, ERR_UNKNOWN_OP, ReviewerOp, parse_ping_params};
use crate::store::{JobOrigin, JobPayload, JobState, ReviewerStore};
use crate::workspace::ReviewerWorkspaceManager;

pub use rpc_server::{
    DEFAULT_REVIEWER_FRAME_READ_TIMEOUT, DEFAULT_REVIEWER_FRAME_WRITE_TIMEOUT,
    DEFAULT_REVIEWER_MAX_CONNECTIONS, DEFAULT_REVIEWER_MAX_CONNECTIONS_PER_UID,
    DEFAULT_REVIEWER_MAX_FRAME_BYTES, ReviewerServer, ReviewerServerLimits,
};

struct ActiveJobHandle {
    repo: String,
    pr: u64,
    reviewer_id: String,
    origin: Option<JobOrigin>,
    state_tx: watch::Sender<JobState>,
    cancel_tx: watch::Sender<Option<String>>,
}

pub struct ReviewerDependencies {
    pub broker: Arc<dyn ReviewerBrokerClient>,
    pub github: Arc<GitHubClient>,
    pub workspaces: Arc<ReviewerWorkspaceManager>,
    pub backend: Arc<dyn ReviewBackend>,
    pub clock: Arc<dyn Clock>,
}

pub struct ReviewerService {
    config: ReviewerConfig,
    limits: ReviewerServerLimits,
    store: ReviewerStore,
    transcripts: Arc<TranscriptDir>,
    broker: Arc<dyn ReviewerBrokerClient>,
    capabilities: CapabilityVerifier,
    verified_pulls: Mutex<VerifiedPulls>,
    github: Arc<GitHubClient>,
    workspaces: Arc<ReviewerWorkspaceManager>,
    oracle: ConflictOracle,
    backend: Arc<dyn ReviewBackend>,
    clock: Arc<dyn Clock>,
    total_slots: Arc<Semaphore>,
    session_slots: Arc<Semaphore>,
    repo_slots: Mutex<HashMap<String, Weak<Semaphore>>>,
    /// At most one write per comparison to its `Pair review` check is in flight.
    panel_locks: PanelLocks,
    active_jobs: Mutex<HashMap<String, ActiveJobHandle>>,
    /// The stored IDs of the replies that are being posted. Two attempts at once would post one twice.
    posting: Mutex<HashSet<String>>,
    job_tasks: tokio::sync::Mutex<JoinSet<()>>,
    shutting_down: watch::Sender<bool>,
}

fn transcribe_end(
    transcript: &TranscriptScope,
    result: &Result<ReviewBackendOutput, BackendError>,
) {
    transcript.event(
        "invocation_end",
        match result {
            Ok(output) => json!({"outcome": "answered", "findings": output.answer.finding_count()}),
            Err(error) => error.record(),
        },
    );
    if matches!(
        result,
        Err(BackendError::Cancelled | BackendError::Timeout(_))
    ) {
        transcript.lose_output();
    }
}

impl ReviewerService {
    pub fn new(
        config: ReviewerConfig,
        store: ReviewerStore,
        deps: ReviewerDependencies,
        limits: ReviewerServerLimits,
    ) -> Self {
        let total_slots = Arc::new(Semaphore::new(config.max_concurrent_total.max(1)));
        let session_slots = Arc::new(Semaphore::new(config.max_concurrent_sessions.max(1)));
        let capabilities = CapabilityVerifier::new(
            deps.broker.clone(),
            Arc::clone(&deps.clock),
            RevocationPolicy::AskBroker,
        );
        let transcripts = Arc::new(TranscriptDir::new(config.state_dir.join("transcripts")));
        let store = store
            .with_pr_job_allowance(config.pr_job_allowance)
            .with_pr_track_job_allowance(config.pr_track_job_allowance);
        Self {
            config,
            limits,
            store,
            transcripts,
            broker: deps.broker,
            capabilities,
            verified_pulls: Mutex::default(),
            github: deps.github,
            workspaces: deps.workspaces,
            oracle: ConflictOracle::new(),
            backend: deps.backend,
            clock: deps.clock,
            total_slots,
            session_slots,
            repo_slots: Mutex::new(HashMap::new()),
            panel_locks: PanelLocks::default(),
            active_jobs: Mutex::new(HashMap::new()),
            posting: Mutex::new(HashSet::new()),
            job_tasks: tokio::sync::Mutex::new(JoinSet::new()),
            shutting_down: watch::Sender::new(false),
        }
    }

    pub fn with_system_defaults(
        config: ReviewerConfig,
        broker: Arc<dyn ReviewerBrokerClient>,
        backend: Arc<dyn ReviewBackend>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let store = ReviewerStore::open(config.db_path())?;
        let workspaces = Arc::new(ReviewerWorkspaceManager::start(
            &config.state_dir,
            config.git_base_url.clone(),
        )?);
        let github = Arc::new(
            GitHubClient::builder()
                .api_base_url(config.api_base_url.as_str())
                .build()?,
        );
        Ok(Self::new(
            config,
            store,
            ReviewerDependencies {
                broker,
                github,
                workspaces,
                backend,
                clock: Arc::new(SystemClock),
            },
            ReviewerServerLimits::default(),
        ))
    }

    async fn execute_backend(
        &self,
        request: ReviewBackendRequest,
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<ReviewBackendOutput, BackendError> {
        let mut cancel = cancel.clone();
        if cancel.borrow().is_some() {
            return Err(BackendError::Cancelled);
        }
        let _permit = tokio::select! {
            biased;
            _ = cancel.changed() => return Err(BackendError::Cancelled),
            permit = Arc::clone(&self.session_slots).acquire_owned() => {
                permit.map_err(|_| BackendError::Cancelled)?
            }
        };
        let known: Vec<_> = sensitive_credential_values(&request.credential_env)
            .cloned()
            .collect();
        let transcript = request.transcript.clone();
        transcript.event(
            "invocation_start",
            json!({
                "harness": request.backend.as_str(),
                "model": request.model,
                "effort": request.effort.as_str(),
                "resumed_session": request.resume_session_id.is_some(),
            }),
        );
        let result = self
            .backend
            .execute(request, cancel)
            .await
            .map_err(|error| {
                let known: Vec<_> = known.iter().map(ExposeSecret::expose_secret).collect();
                error.redacted(&known)
            });
        transcribe_end(&transcript, &result);
        result
    }

    pub fn config(&self) -> &ReviewerConfig {
        &self.config
    }
    pub const fn limits(&self) -> ReviewerServerLimits {
        self.limits
    }
    pub fn store(&self) -> &ReviewerStore {
        &self.store
    }
    pub fn workspaces(&self) -> &Arc<ReviewerWorkspaceManager> {
        &self.workspaces
    }

    /// Marks any persisted `queued`/`running` jobs from a previous daemon run as `failed`
    /// (`daemon_restarted`), publishes the `Pair review` checks that lag behind their panels, and
    /// sweeps orphaned job directories under `workspaces_root`.
    /// Must be invoked at startup before serving requests.
    pub async fn recover_orphaned_jobs(&self) -> foreman_store::StoreResult<usize> {
        let orphans = self
            .store
            .recover_orphaned_jobs_returning_ids(self.clock.now_unix())
            .await?;
        self.recover_panels(&orphans).await?;
        let swept = self.workspaces.sweep_orphaned_job_dirs().await;
        if swept > 0 {
            tracing::warn!(swept, "reclaimed orphaned reviewer workspace directories");
        }
        self.workspaces.prune_base_trees().await;
        Ok(orphans.len())
    }

    /// Gracefully stops active jobs, shuts down the SQLite store, and stops the workspace reaper.
    pub async fn shutdown(self: Arc<Self>) {
        self.shutdown_active_jobs().await;
        let _ = self.store.shutdown().await;
        match Arc::try_unwrap(self) {
            Ok(svc) => match Arc::try_unwrap(svc.workspaces) {
                Ok(ws) => ws.shutdown().await,
                Err(shared_ws) => {
                    let _ = shared_ws.reaper().drain().await;
                }
            },
            Err(shared_svc) => {
                let _ = shared_svc.workspaces.reaper().drain().await;
            }
        }
    }

    /// Refuses new job admissions and signals all active jobs to cancel.
    pub fn begin_shutdown(&self) {
        self.shutting_down.send_replace(true);
        let cancels: Vec<_> = {
            let g = self.active_jobs.lock().unwrap_or_else(|p| p.into_inner());
            g.values().map(|h| h.cancel_tx.clone()).collect()
        };
        for tx in cancels {
            let _ = tx.send(Some("daemon shutting down".to_owned()));
        }
    }

    /// Cancels all in-flight jobs and awaits completion of all background job tasks.
    pub async fn shutdown_active_jobs(&self) {
        self.begin_shutdown();
        let mut tasks = self.job_tasks.lock().await;
        while tasks.join_next().await.is_some() {}
    }

    pub async fn handle_request(
        self: &Arc<Self>,
        peer_role: Option<PeerRole>,
        req: RpcRequest,
    ) -> RpcResponse {
        let Some(role) = peer_role.filter(|role| is_peer_role_allowed(Some(*role))) else {
            return RpcResponse::err(
                req.id,
                RpcError::new(ERR_FORBIDDEN, "caller not authorized for foreman-reviewerd"),
            );
        };
        let op_name = match req.validate() {
            Ok(op) => op.to_owned(),
            Err(err) => return RpcResponse::err(req.id, err),
        };
        let Some(op) = ReviewerOp::parse(&op_name) else {
            return RpcResponse::err(
                req.id,
                RpcError::new(ERR_UNKNOWN_OP, format!("unknown reviewer op: {op_name}")),
            );
        };
        let (id, mut params) = (req.id, req.params);
        if op.is_founder_read() {
            return if role == PeerRole::Founder {
                self.handle_founder_read(id, op, params).await
            } else {
                RpcResponse::err(id, founder_only(op))
            };
        }
        let caller = match Caller::from_request(role, op, &mut params) {
            Ok(caller) => caller,
            Err(err) => return RpcResponse::err(id, err),
        };
        let caller = &caller;
        match op {
            ReviewerOp::Ping => self.handle_ping(id, role, params),
            ReviewerOp::Restart => match RestartAck::authorize(Some(role), &op_name, params) {
                Ok(ack) => RpcResponse::ok(id, json!(ack)),
                Err(err) => RpcResponse::err(id, err),
            },
            ReviewerOp::Review => self.handle_review(id, caller, params).await,
            ReviewerOp::Discuss => self.handle_discuss(id, caller, params).await,
            ReviewerOp::Respond => self.handle_respond(id, caller, params).await,
            ReviewerOp::Status => self.handle_status(id, caller, params).await,
            ReviewerOp::Result => self.handle_result(id, caller, params).await,
            ReviewerOp::Wait => self.handle_wait(id, caller, params).await,
            ReviewerOp::Cancel => self.handle_cancel(id, caller, params).await,
            ReviewerOp::MergePlan => self.handle_merge_plan(id, caller, params).await,
            ReviewerOp::ListJobs | ReviewerOp::Transcript => RpcResponse::err(id, founder_only(op)),
        }
    }

    fn handle_ping(&self, id: Uuid, role: PeerRole, params: Value) -> RpcResponse {
        if let Err(err) = parse_ping_params(params) {
            return RpcResponse::err(id, err);
        }
        let (profile, roles_issue) = match self.config.select_reviewer(None) {
            Ok(profile) => (Some(profile), None),
            Err(error) => (None, Some(error)),
        };
        let active = self.active_jobs.lock().map(|g| g.len()).unwrap_or(0);
        RpcResponse::ok(
            id,
            json!({
                "status": "ok",
                "role": role.as_str(),
                "pid": std::process::id(),
                "restart_supported": true,
                "workflow_claims_supported": true,
                "backend": profile.as_ref().map(|profile| profile.backend.as_str()),
                "model": profile.as_ref().map(|profile| &profile.model),
                "effort": profile.as_ref().map(|profile| profile.effort.as_str()),
                "roles_file": {
                    "path": self.config.roles_path.display().to_string(),
                    "state": roles_issue.as_ref().map_or("ok", |issue| issue.state),
                    "error": roles_issue.map(|issue| issue.message),
                },
                "leftover_role_keys": self.config.leftover_role_keys,
                "active_jobs": active,
                "workflow_panel_tracks": self.config.workflow_panel_tracks(),
                "pr_job_allowance": self.config.pr_job_allowance,
                "pr_track_job_allowance": self.config.pr_track_job_allowance,
                "max_concurrent_per_repo": self.config.max_concurrent_per_repo,
                "max_concurrent_total": self.config.max_concurrent_total,
                "max_concurrent_sessions": self.config.max_concurrent_sessions,
            }),
        )
    }

    /// Checked before a job posts or records anything, so it never ends in a result that no one can
    /// read.
    fn ensure_readable(&self, summary: &str, payload: &JobPayload) -> Result<(), JobFailure> {
        let encoded = job_status::result_size(summary, payload);
        let max_bytes = self.limits.result_bytes();
        if encoded <= max_bytes {
            return Ok(());
        }
        Err(JobFailure::failed(
            ERR_BACKEND_ERROR,
            format!(
                "the answer and its {} open findings exceed {max_bytes} bytes",
                payload.findings.len()
            ),
        ))
    }
}
