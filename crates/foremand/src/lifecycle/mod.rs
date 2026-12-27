use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use foreman_git::{BaseTreeManager, MirrorManager, RepoSlug};
use foreman_protocol::{LaneAccount, LaneExitOutcome, LaneResumeReason, LaneState, WatchEvent};
pub use foreman_protocol::{
    LaneSelector, LaunchBatchResult, LaunchEntry, LaunchParams as LaunchRequest,
};
use foreman_runtime::{
    DirectPipeTransport, LaneRuntime, PortLease, ProcessIdentity, SessionTransport,
};
use foreman_store::{
    ExitHandoffCommit, LaneRecord, LaneTransition, RepoRecord, is_active_lane_state,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as TokioMutex, OwnedRwLockReadGuard, RwLock, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::core::{DaemonCore, WeakLockMap};
use crate::error::{ForemandError, ForemandResult};
use crate::workspace_access::{
    OsRestrictedWorkspaceDeleter, OsWorkspaceAccessPreparer, RestrictedWorkspaceDeleter,
    WorkspaceAccessPreparer, WorkspaceReclaimManager,
};

use output_log::LaneLogs;
use telemetry::{BoundGeneration, MetricsFeed};

mod admission;
mod lane_monitor;
mod lane_result;
mod launch;
mod linked_pulls;
mod log_dir;
mod mirror_auth;
mod output_log;
mod queued_launch;
mod resume;
mod supervisor;
mod telemetry;
mod verify;

pub(crate) use lane_monitor::LaneMonitor;
pub(crate) use linked_pulls::linked_pull;
pub use log_dir::{LaneLogDir, LaneLogFile, LaneLogFiles, StoredLaneLog};
pub use mirror_auth::{EnvMirrorAuthProvider, MirrorAuthProvider};
pub use resume::ResumeLaneRequest;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkArmedResult {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub pr_number: u64,
    pub state: LaneState,
    pub capability_revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeResult {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub reason: LaneResumeReason,
    pub dry_run: bool,
    pub previous_state: LaneState,
    pub new_state: LaneState,
    pub pid: Option<u32>,
    pub port_base: Option<u16>,
    pub capability_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopResult {
    pub attempt_id: String,
    pub repo: String,
    pub issue: u64,
    pub dry_run: bool,
    pub previous_state: LaneState,
    pub new_state: LaneState,
    pub capability_revoked: bool,
    pub exit: Option<LaneExitOutcome>,
}

/// Outcome of an atomic [`LaneLifecycle::retire_lane`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireLaneOutcome {
    Retired {
        previous_state: LaneState,
        stopped_active_lane: bool,
    },
    AlreadyTerminal(LaneState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedLane {
    pub attempt_id: String,
    pub issue: u64,
    pub pr_number: Option<u64>,
    pub previous_state: LaneState,
    pub new_state: LaneState,
    pub workspace_reclaimed: bool,
    pub capability_revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyResult {
    pub repo: String,
    pub dry_run: bool,
    pub verified: Vec<VerifiedLane>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenerationPhase {
    Live,
    /// Failed to activate and still alive. Retry a failed identity write before detach.
    Interrupted {
        pending_port_base: Option<u16>,
    },
    DepartingParked,
    DepartingAutoParked,
}

impl GenerationPhase {
    fn is_departing(self) -> bool {
        matches!(self, Self::DepartingParked | Self::DepartingAutoParked)
    }
}

pub(crate) struct AutoParkedProcess {
    identity: ProcessIdentity,
    attached: bool,
}

struct GenerationHandle {
    identity: ProcessIdentity,
    port_lease: Option<PortLease>,
    capability_id: Option<Uuid>,
    cap_exp_unix: Option<i64>,
    tmpdir: Option<PathBuf>,
    watch_generation: u64,
    bound: Option<BoundGeneration>,
    metrics: Option<MetricsFeed>,
    phase: GenerationPhase,
}

#[derive(Default)]
struct ActiveLane {
    live: Option<GenerationHandle>,
    departing: Vec<GenerationHandle>,
}

impl ActiveLane {
    fn attach(&mut self, generation: GenerationHandle) {
        if generation.phase.is_departing() {
            self.departing.push(generation);
        } else if let Some(mut previous) = self.live.replace(generation) {
            previous.phase = GenerationPhase::DepartingParked;
            self.departing.push(previous);
        }
    }

    fn generation(&self, watch_generation: u64) -> Option<&GenerationHandle> {
        self.live
            .iter()
            .chain(&self.departing)
            .find(|generation| generation.watch_generation == watch_generation)
    }
}

/// Supervises lane attempts across admission, execution, parking, recovery, and teardown.
pub struct LaneLifecycle {
    core: Arc<DaemonCore>,
    runtime: Arc<dyn LaneRuntime>,
    session_transport: Arc<dyn SessionTransport>,
    lane_logs: LaneLogs,
    mirrors: Arc<MirrorManager>,
    base_trees: Arc<BaseTreeManager>,
    workspace_access: Arc<dyn WorkspaceAccessPreparer>,
    reclaimer: WorkspaceReclaimManager,
    mirror_auth: Arc<dyn MirrorAuthProvider>,
    repo_admission_locks: WeakLockMap<String>,
    pub(crate) queued_launches: queued_launch::QueuedLaunchQueue,
    attempt_locks: WeakLockMap<String>,
    lane_tmpdir_locks: WeakLockMap<(LaneAccount, String)>,
    next_watch_generation: AtomicU64,
    active_lanes: TokioMutex<HashMap<String, ActiveLane>>,
    in_flight_attempts: TokioMutex<HashSet<String>>,
    starts_open: Arc<RwLock<bool>>,
    exit_tasks: TokioMutex<JoinSet<()>>,
    shutdown_tx: watch::Sender<bool>,
}

impl LaneLifecycle {
    pub fn new(
        core: Arc<DaemonCore>,
        runtime: Arc<dyn LaneRuntime>,
        workspace_access: Option<Arc<dyn WorkspaceAccessPreparer>>,
        workspace_deleter: Option<Arc<dyn RestrictedWorkspaceDeleter>>,
        mirror_auth: Option<Arc<dyn MirrorAuthProvider>>,
    ) -> ForemandResult<Self> {
        let cfg = &core.config;
        let mirrors = Arc::new(MirrorManager::new(&cfg.mirrors_root));
        let base_trees = Arc::new(BaseTreeManager::new(&cfg.bases_root));
        let workspace_access = workspace_access.unwrap_or_else(|| {
            Arc::new(OsWorkspaceAccessPreparer::for_policy(
                cfg.workspace_provision_helper.clone(),
                &cfg.lane_identity,
            ))
        });
        let deleter =
            workspace_deleter.unwrap_or_else(|| Arc::new(OsRestrictedWorkspaceDeleter::new()));
        let reclaimer = WorkspaceReclaimManager::start(
            &cfg.workspaces_root,
            &cfg.trash_root,
            &cfg.lane_identity,
            deleter,
        )?;
        let mirror_auth = mirror_auth.unwrap_or_else(|| Arc::new(EnvMirrorAuthProvider::new()));
        let lane_logs = LaneLogs::new(Arc::new(LaneLogDir::new(cfg.lane_logs_dir.clone())));
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Self {
            core,
            runtime,
            session_transport: Arc::new(DirectPipeTransport),
            lane_logs,
            mirrors,
            base_trees,
            workspace_access,
            reclaimer,
            mirror_auth,
            repo_admission_locks: WeakLockMap::new(64),
            queued_launches: queued_launch::QueuedLaunchQueue::default(),
            attempt_locks: WeakLockMap::new(64),
            lane_tmpdir_locks: WeakLockMap::new(64),
            next_watch_generation: AtomicU64::new(0),
            active_lanes: TokioMutex::new(HashMap::new()),
            in_flight_attempts: TokioMutex::new(HashSet::new()),
            starts_open: Arc::new(RwLock::new(true)),
            exit_tasks: TokioMutex::new(JoinSet::new()),
            shutdown_tx,
        })
    }

    pub(crate) fn with_session_transport(mut self, transport: Arc<dyn SessionTransport>) -> Self {
        self.session_transport = transport;
        self
    }

    pub(crate) fn with_lane_log_files(mut self, files: Arc<dyn LaneLogFiles>) -> Self {
        self.lane_logs = LaneLogs::new(files);
        self
    }

    pub fn workspaces_root(&self) -> &Path {
        self.reclaimer.workspaces_root()
    }
    pub async fn drain_reclaimer(&self) -> ForemandResult<()> {
        self.reclaimer.drain().await
    }
    pub fn attempt_lock_waiters(&self, attempt_id: &str) -> usize {
        self.attempt_locks.active_holders(attempt_id)
    }
    async fn load_repo(&self, repo: &str) -> ForemandResult<RepoRecord> {
        self.core
            .store
            .get_repo(repo)
            .await?
            .ok_or_else(|| ForemandError::NotFound {
                entity: "repo",
                key: repo.to_owned(),
            })
    }
    async fn require_lane(&self, id: &str) -> ForemandResult<LaneRecord> {
        self.core
            .store
            .get_lane(id)
            .await?
            .ok_or_else(|| ForemandError::NotFound {
                entity: "lane",
                key: id.to_owned(),
            })
    }
    async fn commit_lane_transition(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        event: Option<WatchEvent>,
        leases: Vec<PortLease>,
    ) -> ForemandResult<LaneRecord> {
        let store = &self.core.store;
        match event {
            Some(event @ WatchEvent::LaneExited { .. }) => self
                .commit_exit_transition(attempt_id, transition, None, (event, false, leases))
                .await
                .map(|(lane, _)| lane),
            Some(event) => {
                let (lane, _) = self
                    .core
                    .commit_event(event, |row, now| async move {
                        let result = store
                            .transition_lane_with_event(attempt_id, transition, row, now)
                            .await;
                        drop(leases);
                        result
                    })
                    .await?;
                Ok(lane)
            }
            None => {
                let result = store.transition_lane(attempt_id, transition).await;
                drop(leases);
                Ok(result?)
            }
        }
    }

    async fn commit_exit_transition(
        &self,
        attempt_id: &str,
        transition: LaneTransition,
        handoff: Option<ExitHandoffCommit>,
        (event, inferred_hand_back, leases): (WatchEvent, bool, Vec<PortLease>),
    ) -> ForemandResult<(LaneRecord, bool)> {
        let store = &self.core.store;
        let attempted_handoff = handoff.is_some();
        let parked_at = crate::core::build_new_event(&event)?.created_at;
        let (committed, _) = self
            .core
            .commit_derived_events(|now| async move {
                let result = store
                    .transition_lane_exit_with_events(
                        attempt_id,
                        (transition, handoff),
                        (parked_at, now),
                        move |updated, handoff_recorded| {
                            let final_event = reconcile_exit_event(
                                event,
                                updated.pr_number,
                                attempted_handoff && !handoff_recorded,
                                inferred_hand_back,
                            );
                            let row = crate::core::build_new_event(&final_event)?;
                            Ok((row, final_event))
                        },
                    )
                    .await;
                drop(leases);
                result
            })
            .await?;
        Ok(committed)
    }
    pub async fn resolve_lane(&self, selector: &LaneSelector) -> ForemandResult<LaneRecord> {
        match selector {
            LaneSelector::AttemptId(id) => self.require_lane(id).await,
            LaneSelector::RepoIssue { repo, issue } => {
                let slug = RepoSlug::parse(repo)?.canonical();
                let lanes = self
                    .core
                    .store
                    .list_lanes_for_issue(slug.as_str(), *issue)
                    .await?;
                lanes
                    .iter()
                    .rev()
                    .find(|l| is_active_lane_state(l.state))
                    .or_else(|| lanes.iter().rev().find(|l| !l.retired_without_process()))
                    .or_else(|| lanes.last())
                    .cloned()
                    .ok_or_else(|| ForemandError::NotFound {
                        entity: "lane",
                        key: format!("{}#{issue}", slug.as_str()),
                    })
            }
        }
    }

    fn start_permit(&self) -> ForemandResult<OwnedRwLockReadGuard<bool>> {
        Arc::clone(&self.starts_open)
            .try_read_owned()
            .ok()
            .filter(|open| **open)
            .ok_or_else(|| conflict("lane lifecycle is shutting down"))
    }

    async fn run_start<T: Send + 'static>(
        permit: OwnedRwLockReadGuard<bool>,
        start: impl Future<Output = ForemandResult<T>> + Send + 'static,
    ) -> ForemandResult<T> {
        tokio::spawn(async move {
            let _permit = permit;
            start.await
        })
        .await
        .map_err(|err| ForemandError::TaskJoin(err.to_string()))?
    }
}
fn reconcile_exit_event(
    mut event: WatchEvent,
    actual_pr: Option<u64>,
    handoff_rejected: bool,
    inferred_hand_back: bool,
) -> WatchEvent {
    if let WatchEvent::LaneExited {
        ref mut pr,
        ref mut outcome,
        ref mut details,
        exit,
        ..
    } = event
    {
        if pr.is_some() && actual_pr.is_none() {
            *pr = None;
            if matches!(outcome.as_deref(), Some("exited_with_pr" | "hand_back")) {
                *outcome = Some(
                    match exit {
                        foreman_protocol::LaneExitOutcome::Signaled { .. } => "signaled",
                        _ => "failed",
                    }
                    .to_owned(),
                );
            }
            if inferred_hand_back {
                details.cause = None;
            }
        } else if actual_pr.is_some() && handoff_rejected && inferred_hand_back {
            *outcome = Some("exited_with_pr".to_owned());
            details.cause = None;
        }
    }
    event
}

fn ws_err(reason: impl Into<String>) -> ForemandError {
    ForemandError::WorkspaceProvision {
        reason: reason.into(),
    }
}
fn conflict(reason: impl Into<String>) -> ForemandError {
    ForemandError::Conflict(reason.into())
}
const fn is_terminal_state(s: LaneState) -> bool {
    matches!(
        s,
        LaneState::Exited | LaneState::Merged | LaneState::Retired
    )
}
fn parse_cap(raw: Option<&str>) -> Option<Uuid> {
    raw.and_then(|s| Uuid::parse_str(s).ok())
}
fn parse_attempt_uuid(raw: &str) -> ForemandResult<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|e| ForemandError::InvalidParams(format!("invalid attempt_id UUID {raw:?}: {e}")))
}
fn persisted_identity(lane: &LaneRecord) -> Option<ProcessIdentity> {
    let pid = lane.pid?;
    let start_time_ns = u64::try_from(lane.start_time_ns?).ok()?;
    Some(ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns,
    })
}
