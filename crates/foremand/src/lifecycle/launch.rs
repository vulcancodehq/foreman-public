use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use foreman_contract::goal::GoalInput;
use foreman_git::{
    DEFAULT_RETAINED_BASE_TREES, ProvisionOptions, RepoSlug, provision_workspace,
    validate_commit_sha,
};
use foreman_harness::AmbientLaneEnv;
use foreman_protocol::observability::{GenerationRoute, StartFailureStage};
use foreman_protocol::redact::SecretScrubber;
use foreman_protocol::{
    CapabilityAudience, FOREMAN_DAEMON_UID_ENV, LaneAccount, LaneResumeReason, LaneState,
    NoticeKind, WatchEvent,
};
use foreman_runtime::{
    OutputChunk, OutputLimits, OutputTailBuffer, PrivilegeStrategy, RuntimeError, SandboxPolicy,
    SessionDescriptor, SessionProcess, SessionRequest, SpawnSpec, SpawnedLane, StopAction,
};
use foreman_store::lanes::{
    LaneCapability, LaneReservation, RoutePersistUpdate, SpawnedLaneActivation,
};
use foreman_store::sidecar::OwedFollowUp;
use foreman_store::{
    ActivatedLane, EventPruneStats, LaneRecord, LaneTransition, NewEvent, NewLaneGeneration,
    NoticeRecord, PortLeaseRecord, RepoRecord, StoreResult, format_rfc3339_utc,
};
use secrecy::ExposeSecret;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::warn;
use uuid::Uuid;

use crate::broker::{MintLaneCapRequest, MintedLaneCapability};
use crate::config::{DaemonConfig, WorkspaceProvisioningMode};
use crate::core::notice_event;
use crate::core::workflow::WorkflowScope;
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{
    FOREMAN_RESULT_FILENAME, HOMEBREW_RUSTUP_BIN, LaneRole, LaneRoleChoices, LaneRouteTarget,
    NativeHarnessInvocation, NativeLaneEnvPaths, PAIR_LAUNCHER_FILENAME, PairLauncherFile,
    apply_lane_toolchain_env, build_native_lane_env, model_credentials, prepend_lane_bin,
    resolve_lane_cache_directory, resolve_lane_home,
};
#[cfg(target_os = "macos")]
use crate::harness::{append_harness_sandbox_write_paths, append_lane_sandbox_read_denials};
use crate::measure::declaration_identity;
use crate::scheduler::ResolvedRoute;
use crate::snapshot_builder::parse_goal_param;
use crate::workspace_access::{
    CheckoutTimings, CredentialMode, LaneCredentials, LaneFiles, LaneFilesRequest, LauncherRequest,
    PrepareFailure, PrepareStage, ProvisionStages, RestrictedGitCheckout, RestrictedLaunch,
    account_dir, init_git_checkout_with, lane_exec_command, lane_tmp_prefix,
    refresh_launch_snapshot, repeat_error,
};

use super::admission::{
    AdmissionContext, NewLanePlan, PlannedIssueLaunch, PreparedLaneExecution,
    validate_launch_issues,
};
use super::mirror_auth::{AuthoritativeRepoPair, GitCowContext, LoadedRepoPair};
use super::output_log::CaptureStart;
use super::supervisor::{
    GenerationAttachment, LoginCheck, OccupancyFeed, OutputPumpConfig, WatchTarget,
};
use super::telemetry::BoundGeneration;
use super::{
    GenerationPhase, LaneLifecycle, LaneSelector, LaunchBatchResult, LaunchEntry, LaunchRequest,
    conflict, is_terminal_state, ws_err,
};

pub(super) type SpawnedMeta = (LaneRecord, u32, u16, Uuid);

type LaneOutput = (
    mpsc::Receiver<OutputChunk>,
    OutputTailBuffer,
    watch::Receiver<bool>,
);

pub(super) enum SpawnFailure {
    NotSpawned(ForemandError),
    Spawned(ForemandError),
}

impl SpawnFailure {
    /// Names the closed stage for a failure that the lane's cause reports under `tag`.
    pub(super) fn stage(&self, tag: &str) -> StartFailureStage {
        match (tag, self) {
            ("capability_mint_failed", _) => StartFailureStage::CapabilityMint,
            ("workspace_provision_failed" | "workspace_prepare_failed", _) => {
                StartFailureStage::WorkspacePrepare
            }
            (_, Self::NotSpawned(_)) => StartFailureStage::Spawn,
            (_, Self::Spawned(_)) => StartFailureStage::Activation,
        }
    }

    pub(super) fn cause(&self, stage: &str) -> String {
        let (Self::NotSpawned(err) | Self::Spawned(err)) = self;
        format!("{stage}: {err}")
    }
}

impl From<SpawnFailure> for ForemandError {
    fn from(failure: SpawnFailure) -> Self {
        match failure {
            SpawnFailure::NotSpawned(err) | SpawnFailure::Spawned(err) => err,
        }
    }
}

pub(super) enum LaneActivation {
    Launch {
        started_at: i64,
    },
    Resume {
        reason: LaneResumeReason,
        route_update: Option<RoutePersistUpdate>,
        attempt_spent: bool,
        settled: Option<OwedFollowUp>,
    },
}

impl LaneActivation {
    fn event(
        self,
        target: &WatchTarget,
        now: i64,
    ) -> (
        WatchEvent,
        Option<RoutePersistUpdate>,
        bool,
        Option<OwedFollowUp>,
    ) {
        let (repo, issue, attempt_id) = (target.repo.clone(), target.issue, target.attempt_id);
        match self {
            Self::Launch { started_at } => (
                WatchEvent::LaneStarted {
                    repo,
                    issue,
                    attempt_id,
                    account: target.account,
                    ts_unix: started_at,
                },
                None,
                false,
                None,
            ),
            Self::Resume {
                reason,
                route_update,
                attempt_spent,
                settled,
            } => (
                WatchEvent::LaneResumed {
                    repo,
                    issue,
                    attempt_id,
                    reason,
                    ts_unix: now,
                },
                route_update,
                attempt_spent,
                settled,
            ),
        }
    }
}

pub(super) struct LaneSpawnRequest<'a> {
    pub(super) lane: &'a LaneRecord,
    pub(super) attempt_id: Uuid,
    pub(super) workspace: &'a Path,
    pub(super) planned: PlannedIssueLaunch,
    pub(super) files: Option<LaneFiles>,
    pub(super) minted: &'a MintedLaneCapability,
    pub(super) env: BTreeMap<String, String>,
    pub(super) activation: LaneActivation,
    /// Time spent on preparing the start.
    pub(super) provision: Duration,
}

struct SpawnPreparation<'a> {
    spec: SpawnSpec,
    tmpdir: Option<PathBuf>,
    role: LaneRole,
    facts: NewLaneGeneration,
    minted: &'a MintedLaneCapability,
    activation: LaneActivation,
}

pub(super) struct LaunchAdmission {
    repo: RepoRecord,
    pub(super) context: AdmissionContext,
    goal: Option<GoalInput>,
    base_sha: Option<String>,
    pair: LoadedRepoPair,
    pub(super) execution: LaunchExecution,
}

pub(super) enum LaunchExecution {
    Native(Box<LaneRoleChoices>),
    Explicit(PathBuf),
}

/// A base built before any launch needed it.
pub(crate) struct PrewarmedBase {
    pub(crate) base_sha: String,
    base_cache_hit: bool,
    snapshot_cache_hit: Option<bool>,
    git_refresh: Duration,
}

impl PrewarmedBase {
    pub(crate) fn log(&self, repo: &str, acl_repair: Duration) {
        tracing::info!(
            repo,
            base_sha = self.base_sha,
            base_cache_hit = self.base_cache_hit,
            snapshot_cache_hit = self.snapshot_cache_hit,
            git_refresh_ms = millis(self.git_refresh),
            acl_repair_ms = millis(acl_repair),
            "base pre-warm finished"
        );
    }
}

struct PreparedLaunch {
    cow_ctx: Option<GitCowContext>,
    tree_paths: Option<Vec<String>>,
}

struct BatchLaunchEnv {
    admission_started: Instant,
    repo: String,
    cow_ctx: Option<GitCowContext>,
    base_env: BTreeMap<String, String>,
    started_at: i64,
}

struct PlannedLane {
    id: Uuid,
    workspace: PathBuf,
    plan: PlannedIssueLaunch,
    workflow_scope: WorkflowScope,
}

enum LaunchFailure {
    Mint(ForemandError),
    Provision(ForemandError),
    Spawn(SpawnFailure),
}

impl LaunchFailure {
    fn into_parts(self) -> (&'static str, SpawnFailure) {
        match self {
            Self::Mint(err) => ("capability_mint_failed", SpawnFailure::NotSpawned(err)),
            Self::Provision(err) => ("workspace_provision_failed", SpawnFailure::NotSpawned(err)),
            Self::Spawn(failure) => ("spawn_failed", failure),
        }
    }
}

#[derive(Default)]
struct StartRollback {
    capability: Option<(Uuid, i64)>,
    workspace: Option<PathBuf>,
    sweep_tmpdirs: bool,
}

struct PreparedLane {
    minted: MintedLaneCapability,
    workspace: PathBuf,
    files: Option<LaneFiles>,
    stages: ProvisionStages,
    provision: Duration,
}

struct PrepareTicket {
    launch: RestrictedLaunch,
    reply: oneshot::Sender<Result<LaneFiles, PrepareFailure>>,
}

type PrepareQueue = mpsc::UnboundedSender<PrepareTicket>;

#[derive(Default)]
struct LaneTiming {
    prep: Duration,
    spawn: Duration,
    stages: ProvisionStages,
}

impl LaneTiming {
    fn slowest(self, other: Self) -> Self {
        Self {
            prep: self.prep.max(other.prep),
            spawn: self.spawn.max(other.spawn),
            stages: self.stages.slowest(other.stages),
        }
    }

    fn log(&self, batch: &BatchLaunchEnv, lanes: usize, failed: usize) {
        let stages = &self.stages;
        let cow = batch.cow_ctx.as_ref();
        let base_refresh = cow.map_or(Duration::ZERO, |cow| cow.base_refresh);
        tracing::info!(
            repo = %batch.repo,
            lanes,
            failed,
            base_cache_hit = cow.map(|cow| cow.base_cache_hit),
            snapshot_cache_hit = stages.snapshot_cache_hit,
            git_refresh_ms = millis(base_refresh + stages.git_refresh),
            acl_cache_hit = stages.acl_cache_hit,
            acl_repair_ms = millis(stages.acl_repair),
            clone_ms = millis(stages.checkout.clone),
            mode_restore_ms = millis(stages.checkout.mode_restore),
            git_setup_ms = millis(stages.checkout.git_setup),
            prep_ms = millis(self.prep),
            spawn_ms = millis(self.spawn),
            total_ms = millis(batch.admission_started.elapsed()),
            "lane batch launch finished"
        );
    }
}

impl LaneLifecycle {
    fn code_dirs(&self) -> [PathBuf; 2] {
        [self.mirrors.mirrors_dir(), self.base_trees.bases_dir()]
    }

    /// Builds what a launch at `repo`'s stored default head reads, except the lane grants.
    /// Returns `None` if launches need no base.
    pub(crate) async fn prewarm_base(&self, repo: &str) -> ForemandResult<Option<PrewarmedBase>> {
        let cfg = &self.core.config;
        let repo = self.load_repo(repo).await?;
        let (WorkspaceProvisioningMode::GitCow, Some(sha)) =
            (cfg.workspace_provisioning, repo.default_sha.as_deref())
        else {
            return Ok(None);
        };
        let slug = RepoSlug::parse(&repo.repo)?.canonical();
        let started = Instant::now();
        let sha = validate_commit_sha(sha)?;
        let cow = self.prepare_batch_base(&slug, &repo, sha).await?;
        let snapshot_cache_hit = if cfg.lane_identity.restricted_users().is_empty() {
            None
        } else {
            let snapshot = refresh_launch_snapshot(cow.checkout()).await;
            Some(snapshot.is_some_and(|snapshot| snapshot.cache_hit))
        };
        Ok(Some(PrewarmedBase {
            base_sha: cow.base_sha,
            base_cache_hit: cow.base_cache_hit,
            snapshot_cache_hit,
            git_refresh: started.elapsed(),
        }))
    }

    /// Removes `repo`'s old base trees, but never the one at `built_sha` or at the default head
    /// stored now, which may have moved since that build. Returns how many it removed.
    pub(crate) async fn prune_stale_base_trees(
        &self,
        repo: &str,
        built_sha: &str,
    ) -> ForemandResult<usize> {
        if self.core.config.workspace_provisioning != WorkspaceProvisioningMode::GitCow {
            return Ok(0);
        }
        let stored = self.core.store.get_repo(repo).await?;
        let current = stored.and_then(|repo| repo.default_sha);
        let keep: Vec<&str> = std::iter::once(built_sha)
            .chain(current.as_deref())
            .collect();
        self.base_trees
            .prune_base_trees(&RepoSlug::parse(repo)?, &keep, DEFAULT_RETAINED_BASE_TREES)
            .await
            .map_err(|err| ws_err(format!("prune base trees of {repo}: {err}")))
    }

    /// Grants every configured restricted lane user read access to the mirrors and base trees.
    /// A failure is logged rather than fatal: each launch grants again for its own lane user.
    pub async fn grant_lane_code_access(&self) {
        let users: Vec<String> = self
            .core
            .config
            .lane_identity
            .restricted_users()
            .into_iter()
            .map(str::to_owned)
            .collect();
        if users.is_empty() {
            return;
        }
        let (prep, dirs) = (Arc::clone(&self.workspace_access), self.code_dirs());
        let joined = tokio::task::spawn_blocking(move || {
            let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
            for user in &users {
                if let Err(err) = prep.grant_lane_code_access(user, &dirs) {
                    warn!(user = %user, error = %err, "failed to grant lane read access to repository code");
                }
            }
        })
        .await;
        if let Err(err) = joined {
            warn!(error = %err, "lane code access grant task failed");
        }
    }
    pub(super) fn workspace_path_for(
        &self,
        account: LaneAccount,
        slug: &RepoSlug,
        issue: u64,
        attempt_id: Uuid,
    ) -> PathBuf {
        let c = slug.canonical();
        self.reclaimer
            .workspaces_root()
            .join(account_dir(account))
            .join(c.owner())
            .join(c.name())
            .join(format!("issue-{issue}-{attempt_id}"))
    }
    /// Mints a capability with the grants stored on `lane` that the host still allows. `launch`
    /// carries the refusals already decided at launch, which this reports with its own.
    pub(super) async fn mint_lane_cap(
        &self,
        lane: &LaneRecord,
        attempt_id: Uuid,
        launch: Option<WorkflowScope>,
    ) -> ForemandResult<MintedLaneCapability> {
        let workflow_grants = self.core.narrow_workflows(lane, attempt_id, launch).await?;
        let req = MintLaneCapRequest {
            aud: CapabilityAudience::Relay,
            repo: lane.repo.clone(),
            issue: lane.issue,
            attempt_id,
            account: lane.account,
            ttl_secs: self.core.config.lane_capability_ttl_secs,
            workflow_grants,
        };
        let minted = self.core.broker.mint_capability(req).await?;
        self.core.register_minted_capability(&minted);
        Ok(minted)
    }

    pub async fn launch_batch(
        self: &Arc<Self>,
        req: LaunchRequest,
    ) -> ForemandResult<LaunchBatchResult> {
        self.launch_batch_with_review(req, None).await
    }

    pub(super) async fn launch_batch_with_review(
        self: &Arc<Self>,
        req: LaunchRequest,
        review: Option<&super::queued_launch::QueueReview>,
    ) -> ForemandResult<LaunchBatchResult> {
        let admission_started = Instant::now();
        let slug = RepoSlug::parse(&req.repo)?.canonical();
        let repo = slug.as_str();
        if req.route.trim().is_empty() {
            return Err(ForemandError::InvalidParams(
                "route must not be empty".into(),
            ));
        }
        validate_launch_issues(&req.issues)?;
        self.core.require_relay_policy().await?;
        let goal = parse_goal_param(req.goal.as_ref())?;
        let cfg = &self.core.config;
        let execution = match req
            .command
            .clone()
            .or_else(|| cfg.default_lane_program.clone())
        {
            Some(program) => LaunchExecution::Explicit(program),
            None => LaunchExecution::Native(Box::new(LaneRoleChoices::for_launch(cfg)?)),
        };
        self.prewarm_admission(repo).await?;
        let mut admitted = self.admit_launch(&slug, &req, goal, execution).await?;
        if let Some(review) = review {
            review.validate(&admitted.context.state)?;
        }
        let prepared = self.prepare_launch(&slug, &req, &admitted).await?;
        let started_at = self.core.clock.now_unix();
        self.prewarm_admission(repo).await?;
        let admission = self.lock_admission(repo).await;
        let (cow_ctx, plans) = self
            .revalidate_prepared_launch(&req, &mut admitted, prepared, review)
            .await?;
        if req.dry_run {
            return Ok(self.describe_launch(&slug, &req, &admitted.context, plans));
        }
        let permit = self.start_permit()?;
        let touches = req.issues.iter().map(|&n| admitted.context.touches(n));
        let scopes = self.core.request_workflows(repo, touches.collect()).await;
        let plans = plans.into_iter().zip(scopes).collect();
        let mut in_flight = self.in_flight_attempts.lock().await;
        let (reserved, prepared) = self
            .reserve_batch(&slug, &req.issues, plans, started_at)
            .await?;
        in_flight.extend(reserved.iter().map(|record| record.attempt_id.clone()));
        drop(in_flight);
        drop(admission);
        let shared = Arc::new(BatchLaunchEnv {
            admission_started,
            repo: repo.to_owned(),
            cow_ctx,
            base_env: lane_env(cfg, req.env),
            started_at,
        });
        let lifecycle = Arc::clone(self);
        Self::run_start(permit, async move {
            lifecycle
                .launch_reserved_batch(shared, reserved, prepared)
                .await
        })
        .await
    }

    async fn admit_launch(
        &self,
        slug: &RepoSlug,
        req: &LaunchRequest,
        goal: Option<GoalInput>,
        execution: LaunchExecution,
    ) -> ForemandResult<LaunchAdmission> {
        let (repo, state) = self.load_admission_state(slug.as_str()).await?;
        let context = AdmissionContext::new(&repo, state);
        context.check_goal(goal.as_ref(), &req.issues)?;
        context.check_default_exclude_labels(&self.core, goal.as_ref(), &req.issues)?;
        self.core
            .check_live_exclude_labels(&repo.repo, &req.issues, goal.as_ref())
            .await?;
        self.core
            .refuse_unmergeable_visual_qa(&repo.repo, repo.config_yaml.as_deref())?;
        self.refuse_armed_pulls(&context, &req.issues)?;
        let base_sha = match req.base_sha.as_deref() {
            Some(sha) => Some(validate_commit_sha(sha)?),
            None => repo
                .default_sha
                .as_deref()
                .and_then(|sha| validate_commit_sha(sha).ok()),
        };
        self.core
            .governor
            .check_launch_admission(slug.as_str(), req.issues.len())
            .await?;
        let pair = self
            .load_trusted_repo_pair(slug, &repo, base_sha.as_deref(), !req.dry_run)
            .await?;
        let admitted = LaunchAdmission {
            repo,
            context,
            goal,
            base_sha,
            pair,
            execution,
        };
        if let LoadedRepoPair::Authoritative(src) = &admitted.pair {
            self.plan_batch_launches(&admitted, req, src, None).await?;
        }
        Self::evaluate_launch_admission(&admitted.context, &req.issues)?;
        Ok(admitted)
    }

    fn refuse_armed_pulls(&self, ctx: &AdmissionContext, issues: &[u64]) -> ForemandResult<()> {
        issues
            .iter()
            .try_for_each(|&issue| self.core.refuse_armed_pull(&ctx.state.pulls, issue, None))
    }

    fn launch_needs_resource_tree(
        &self,
        req: &LaunchRequest,
        ctx: &AdmissionContext,
    ) -> ForemandResult<bool> {
        Ok(!req.dry_run
            && req.command.is_none()
            && self.core.config.default_lane_program.is_none()
            && ctx.needs_resource_tree(&req.issues)?)
    }

    async fn prepare_launch(
        &self,
        slug: &RepoSlug,
        req: &LaunchRequest,
        admitted: &LaunchAdmission,
    ) -> ForemandResult<PreparedLaunch> {
        let cfg = &self.core.config;
        let cow_ctx =
            if !req.dry_run && cfg.workspace_provisioning == WorkspaceProvisioningMode::GitCow {
                let sha = admitted
                    .base_sha
                    .clone()
                    .ok_or_else(|| ws_err(format!("repo {slug} has no valid base_sha")))?;
                Some(self.prepare_batch_base(slug, &admitted.repo, sha).await?)
            } else {
                None
            };
        let (sha, mirror) = match &cow_ctx {
            Some(cow) => (Some(cow.base_sha.as_str()), Some(cow.mirror_path.as_path())),
            None => (admitted.base_sha.as_deref(), None),
        };
        let tree_paths = if self.launch_needs_resource_tree(req, &admitted.context)? {
            Some(Self::read_resource_tree(&admitted.repo, sha, mirror).await?)
        } else {
            None
        };
        Ok(PreparedLaunch {
            cow_ctx,
            tree_paths,
        })
    }

    async fn revalidate_prepared_launch(
        &self,
        req: &LaunchRequest,
        admitted: &mut LaunchAdmission,
        prepared: PreparedLaunch,
        review: Option<&super::queued_launch::QueueReview>,
    ) -> ForemandResult<(Option<GitCowContext>, Vec<NewLanePlan>)> {
        let repo = &admitted.repo.repo;
        let (fresh_repo, state) = self.load_admission_state(repo).await?;
        if let Some(review) = review {
            review.validate(&state)?;
        }
        let default_sha = fresh_repo
            .default_sha
            .as_deref()
            .and_then(|sha| validate_commit_sha(sha).ok());
        if req.base_sha.is_none() && default_sha != admitted.base_sha {
            return Err(conflict(format!(
                "repo {repo} default_sha changed during launch preparation"
            )));
        }
        if fresh_repo.checkout_path != admitted.repo.checkout_path {
            return Err(conflict(format!(
                "repo {repo} checkout_path changed during launch preparation"
            )));
        }
        self.core
            .governor
            .check_launch_admission(repo, req.issues.len())
            .await?;
        let changed = admitted.context.refresh(&fresh_repo, state);
        admitted.context.check_default_exclude_labels(
            &self.core,
            admitted.goal.as_ref(),
            &req.issues,
        )?;
        self.core
            .check_live_exclude_labels(repo, &req.issues, admitted.goal.as_ref())
            .await?;
        self.core.require_relay_policy().await?;
        self.core
            .refuse_unmergeable_visual_qa(repo, fresh_repo.config_yaml.as_deref())?;
        self.refuse_armed_pulls(&admitted.context, &req.issues)?;
        let cow_pair = prepared
            .cow_ctx
            .as_ref()
            .map(|cow| AuthoritativeRepoPair::CheckoutDir(cow.base_tree.clone()));
        let pair = match (&cow_pair, &admitted.pair) {
            (Some(pair), _) | (None, LoadedRepoPair::Authoritative(pair)) => pair,
            (None, LoadedRepoPair::DeferredUntilMirrorReady) => {
                return Err(ws_err("launch did not resolve a Pair source"));
            }
        };
        if prepared.tree_paths.is_none()
            && self.launch_needs_resource_tree(req, &admitted.context)?
        {
            return Err(conflict(
                "sequential resource requirements changed during launch preparation",
            ));
        }
        let plans = self
            .plan_batch_launches(admitted, req, pair, prepared.tree_paths.as_deref())
            .await?;
        if changed {
            admitted.context.settings()?;
            admitted
                .context
                .check_goal(admitted.goal.as_ref(), &req.issues)?;
            Self::evaluate_launch_admission(&admitted.context, &req.issues)?;
        }
        Ok((prepared.cow_ctx, plans))
    }

    pub(super) async fn plan_explicit_launches(
        &self,
        ctx: &AdmissionContext,
        req: &LaunchRequest,
        program: PathBuf,
    ) -> ForemandResult<Vec<NewLanePlan>> {
        let cfg = &self.core.config;
        let foreman_cfg = ctx.settings()?;
        let resolved_route = self
            .core
            .governor
            .resolve_route(&req.route, req.account, None)
            .await?;
        let privilege = cfg
            .lane_identity
            .resolve_privilege(resolved_route.account)?;
        let args = req
            .args
            .clone()
            .unwrap_or_else(|| cfg.default_lane_args.clone());
        Ok(req
            .issues
            .iter()
            .map(|&issue| NewLanePlan {
                skill: ctx.lane_role(issue).skill(foreman_cfg).to_owned(),
                role_selection: None,
                spawn: PlannedIssueLaunch {
                    role: ctx.lane_role(issue),
                    resolved_route: resolved_route.clone(),
                    privilege: privilege.clone(),
                    execution: PreparedLaneExecution::ExplicitCommand {
                        program: program.clone(),
                        args: args.clone(),
                    },
                },
            })
            .collect())
    }

    fn describe_launch(
        &self,
        slug: &RepoSlug,
        req: &LaunchRequest,
        context: &AdmissionContext,
        plans: Vec<NewLanePlan>,
    ) -> LaunchBatchResult {
        let launched = req
            .issues
            .iter()
            .zip(plans)
            .map(|(&issue, planned)| {
                let attempt_num = context
                    .state
                    .lanes
                    .iter()
                    .filter(|lane| lane.issue == issue)
                    .map(|lane| lane.attempt_num)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1);
                let attempt_id = Uuid::new_v4();
                let account = planned.spawn.resolved_route.account;
                LaunchEntry {
                    issue,
                    attempt_id,
                    attempt_num,
                    account,
                    route: planned.spawn.resolved_route.route,
                    state: "planned".into(),
                    workspace_path: self.workspace_path_for(account, slug, issue, attempt_id),
                    pid: None,
                    port_base: None,
                    capability_id: None,
                }
            })
            .collect();
        LaunchBatchResult {
            repo: slug.as_str().to_owned(),
            dry_run: true,
            launched,
        }
    }

    async fn reserve_batch(
        &self,
        slug: &RepoSlug,
        issues: &[u64],
        plans: Vec<(NewLanePlan, WorkflowScope)>,
        started_at: i64,
    ) -> ForemandResult<(Vec<LaneRecord>, Vec<PlannedLane>)> {
        let (reservations, prepared) = issues
            .iter()
            .zip(plans)
            .map(|(&issue, (plan, workflow_scope))| {
                let NewLanePlan {
                    spawn,
                    skill,
                    role_selection,
                } = plan;
                let id = Uuid::new_v4();
                let account = spawn.resolved_route.account;
                let workspace = self.workspace_path_for(account, slug, issue, id);
                let reservation = LaneReservation {
                    attempt_id: id.to_string(),
                    issue,
                    route: spawn.resolved_route.route.clone(),
                    account,
                    role: Some(spawn.role.generation_role()),
                    skill: Some(skill),
                    role_selection,
                    workspace_path: Some(workspace.to_string_lossy().into_owned()),
                    capability_id: None,
                    started_at,
                    workflow_grants: workflow_scope.granted.clone(),
                };
                (
                    reservation,
                    PlannedLane {
                        id,
                        workspace,
                        plan: spawn,
                        workflow_scope,
                    },
                )
            })
            .unzip();
        let reserved = self
            .core
            .store
            .reserve_lanes_atomic(slug.as_str(), reservations)
            .await?
            .map_err(|c| {
                conflict(format!(
                    "issue #{} has active lane {} ({})",
                    c.issue, c.existing_attempt_id, c.existing_state
                ))
            })?;
        Ok((reserved, prepared))
    }

    async fn launch_reserved_batch(
        self: &Arc<Self>,
        shared: Arc<BatchLaunchEnv>,
        reserved: Vec<LaneRecord>,
        prepared: Vec<PlannedLane>,
    ) -> ForemandResult<LaunchBatchResult> {
        let mut indexed = Vec::with_capacity(reserved.len());
        let mut tasks = JoinSet::new();
        let lanes = reserved.len();
        let mut identities = HashMap::with_capacity(lanes);
        let queues = self.start_restricted_preparations(&shared, &prepared);
        for (index, (record, plan)) in reserved.into_iter().zip(prepared).enumerate() {
            let (lc, env) = (Arc::clone(self), Arc::clone(&shared));
            let (issue, attempt_id) = (record.issue, plan.id);
            let queue = queues.get(&record.account).cloned();
            let task =
                tasks.spawn(async move { lc.start_reserved_lane(&env, record, plan, queue).await });
            identities.insert(task.id(), (index, issue, attempt_id));
        }
        drop(queues);
        let mut failures = BTreeMap::new();
        let mut timing = LaneTiming::default();
        while let Some(joined) = tasks.join_next_with_id().await {
            let (id, result) = match joined {
                Ok((id, (lane_timing, result))) => {
                    timing = timing.slowest(lane_timing);
                    (id, result)
                }
                Err(err) => (
                    err.id(),
                    Err(("launch_task_failed", format!("launch_task_failed: {err}"))),
                ),
            };
            let (index, issue, attempt_id) = identities.remove(&id).ok_or_else(|| {
                ForemandError::TaskJoin(format!("missing launch reservation for task {id}"))
            })?;
            self.in_flight_attempts
                .lock()
                .await
                .remove(&attempt_id.to_string());
            match result {
                Ok(entry) => indexed.push((index, entry)),
                Err((stage, cause)) => {
                    warn!(repo = %shared.repo, issue, %attempt_id, stage, %cause, "lane launch failed");
                    failures.insert(
                        index,
                        format!("issue #{issue} (attempt {attempt_id}): {cause}"),
                    );
                }
            };
        }
        timing.log(&shared, lanes, failures.len());
        if !failures.is_empty() {
            self.rollback_partial_batch(indexed).await;
            return Err(ForemandError::LaunchFailed {
                repo: shared.repo.clone(),
                failures: failures.into_values().collect::<Vec<_>>().join("\n"),
            });
        }
        indexed.sort_by_key(|(index, _)| *index);
        Ok(LaunchBatchResult {
            repo: shared.repo.clone(),
            dry_run: false,
            launched: indexed.into_iter().map(|(_, entry)| entry).collect(),
        })
    }

    async fn rollback_partial_batch(&self, launched: Vec<(usize, LaunchEntry)>) {
        for (_, entry) in launched {
            let sel = LaneSelector::AttemptId(entry.attempt_id.to_string());
            match self.stop_lane(&sel, StopAction::Kill, false).await {
                Ok(_) => {
                    self.try_reclaim_workspace(&entry.workspace_path, entry.account)
                        .await;
                }
                Err(stop_err) => {
                    warn!(attempt_id = %entry.attempt_id, error = %stop_err, "failed to roll back partial batch lane")
                }
            }
        }
    }

    fn start_restricted_preparations(
        self: &Arc<Self>,
        shared: &Arc<BatchLaunchEnv>,
        lanes: &[PlannedLane],
    ) -> HashMap<LaneAccount, PrepareQueue> {
        let mut queues = HashMap::new();
        for PlannedLane { plan, .. } in lanes {
            let account = plan.resolved_route.account;
            if !matches!(plan.privilege, PrivilegeStrategy::SudoOnce { .. })
                || queues.contains_key(&account)
            {
                continue;
            }
            let (queue, tickets) = mpsc::unbounded_channel();
            tokio::spawn(Arc::clone(self).prepare_restricted_lanes(
                Arc::clone(shared),
                (account, plan.privilege.clone()),
                tickets,
            ));
            queues.insert(account, queue);
        }
        queues
    }

    async fn prepare_restricted_lanes(
        self: Arc<Self>,
        shared: Arc<BatchLaunchEnv>,
        account: (LaneAccount, PrivilegeStrategy),
        mut tickets: mpsc::UnboundedReceiver<PrepareTicket>,
    ) {
        let (mut launches, mut replies) = (Vec::new(), Vec::new());
        while let Some(PrepareTicket { launch, reply }) = tickets.recv().await {
            launches.push(launch);
            replies.push(reply);
        }
        if launches.is_empty() {
            return;
        }
        match self.run_preparation(shared, account, launches).await {
            Ok(results) => {
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            Err(err) => {
                for reply in replies {
                    let _ = reply.send(Err(repeat_error(&err).into()));
                }
            }
        }
    }

    async fn run_preparation(
        &self,
        shared: Arc<BatchLaunchEnv>,
        (account, privilege): (LaneAccount, PrivilegeStrategy),
        launches: Vec<RestrictedLaunch>,
    ) -> ForemandResult<Vec<Result<LaneFiles, PrepareFailure>>> {
        let prefixes: BTreeSet<String> = launches
            .iter()
            .map(|launch| lane_tmp_prefix(launch.id))
            .collect();
        let mut guards = Vec::with_capacity(prefixes.len());
        for prefix in prefixes {
            let lock = self.lane_tmpdir_locks.get((account, prefix));
            guards.push(lock.lock_owned().await);
        }
        let (ws_root, prep, code_dirs) = (
            self.reclaimer.workspaces_root().to_path_buf(),
            Arc::clone(&self.workspace_access),
            self.code_dirs(),
        );
        let lanes = launches.len();
        tokio::task::spawn_blocking(move || {
            let git = shared.cow_ctx.as_ref().map(GitCowContext::checkout);
            let granting = Instant::now();
            let mut acl_cache_hit = None;
            if let (Some(_), PrivilegeStrategy::SudoOnce { target_user, .. }) = (git, &privilege) {
                let dirs: Vec<&Path> = code_dirs.iter().map(PathBuf::as_path).collect();
                acl_cache_hit = Some(prep.grant_lane_code_access(target_user, &dirs)?);
            }
            let acl_repair = granting.elapsed();
            let mut lanes =
                prep.prepare_restricted_launches(&ws_root, &privilege, git, &launches)?;
            for files in lanes.iter_mut().flatten() {
                files.stages.acl_repair = acl_repair;
                files.stages.acl_cache_hit = acl_cache_hit;
            }
            Ok(lanes)
        })
        .await
        .unwrap_or_else(|err| {
            let stopped =
                || PrepareFailure::unknown_outcome(ForemandError::TaskJoin(err.to_string()));
            Ok((0..lanes).map(|_| Err(stopped())).collect())
        })
    }

    async fn start_reserved_lane(
        self: &Arc<Self>,
        batch: &BatchLaunchEnv,
        record: LaneRecord,
        planned: PlannedLane,
        queue: Option<PrepareQueue>,
    ) -> (LaneTiming, Result<LaunchEntry, (&'static str, String)>) {
        let mut rollback = StartRollback::default();
        let started = Instant::now();
        let prepared = self
            .prepare_reserved_lane(batch, &record, (&planned, queue), &mut rollback)
            .await;
        let prep = started.elapsed();
        let stages = prepared
            .as_ref()
            .map_or_else(|_| ProvisionStages::default(), |prepared| prepared.stages);

        let lock = self.attempt_locks.get(record.attempt_id.clone());
        let _guard = lock.lock().await;
        let spawning = Instant::now();
        let started = match prepared {
            Ok(mut prepared) => {
                prepared.provision = prep;
                self.spawn_reserved_lane(batch, &record, planned, prepared)
                    .await
            }
            Err(err) => Err(err),
        };
        let timing = LaneTiming {
            prep,
            spawn: spawning.elapsed(),
            stages,
        };
        let result = match started {
            Ok(entry) => Ok(entry),
            Err(failure) => {
                let (tag, failure) = failure.into_parts();
                let cause = self
                    .rollback_starting_lane(&record, rollback, tag, &failure)
                    .await;
                Err((tag, cause))
            }
        };
        (timing, result)
    }

    async fn prepare_reserved_lane(
        &self,
        batch: &BatchLaunchEnv,
        lane: &LaneRecord,
        (planned, queue): (&PlannedLane, Option<PrepareQueue>),
        rollback: &mut StartRollback,
    ) -> Result<PreparedLane, LaunchFailure> {
        let minted = self
            .mint_lane_cap(lane, planned.id, Some(planned.workflow_scope.clone()))
            .await
            .map_err(LaunchFailure::Mint)?;
        rollback.capability = Some((minted.cap_id, minted.claims.exp_unix));
        let (workspace, files, stages) = match queue {
            Some(queue) => {
                let files = self
                    .prepare_restricted_lane(planned, lane, queue, rollback)
                    .await?;
                let stages = files.stages;
                (planned.workspace.clone(), Some(files), stages)
            }
            None => {
                let (workspace, checkout) = self
                    .provision_launch_workspace(
                        &planned.workspace,
                        batch.cow_ctx.clone(),
                        &planned.plan.privilege,
                    )
                    .await
                    .map_err(LaunchFailure::Provision)?;
                let stages = ProvisionStages {
                    checkout,
                    ..ProvisionStages::default()
                };
                (workspace, None, stages)
            }
        };
        rollback.workspace = Some(workspace.clone());
        Ok(PreparedLane {
            minted,
            workspace,
            files,
            stages,
            provision: Duration::ZERO,
        })
    }

    async fn prepare_restricted_lane(
        &self,
        planned: &PlannedLane,
        lane: &LaneRecord,
        queue: PrepareQueue,
        rollback: &mut StartRollback,
    ) -> Result<LaneFiles, LaunchFailure> {
        let account = lane.account;
        let files = self
            .lane_files_request(&lane.repo, &planned.plan.execution, account, planned.id)
            .await
            .map_err(|err| LaunchFailure::Spawn(SpawnFailure::NotSpawned(err)))?;
        let (reply, prepared) = oneshot::channel();
        let launch = RestrictedLaunch {
            id: planned.id,
            workspace: planned.workspace.clone(),
            files,
        };
        let _ = queue.send(PrepareTicket { launch, reply });
        drop(queue);
        let failure = match prepared.await {
            Ok(Ok(files)) => return Ok(files),
            Ok(Err(failure)) => failure,
            Err(_) => PrepareFailure::unknown_outcome(ForemandError::TaskJoin(
                "restricted lane preparation stopped".into(),
            )),
        };
        if failure.may_leave_files {
            rollback.workspace = Some(planned.workspace.clone());
            rollback.sweep_tmpdirs = true;
        }
        Err(match failure.stage {
            PrepareStage::Workspace => LaunchFailure::Provision(failure.error),
            PrepareStage::LaneFiles => {
                LaunchFailure::Spawn(SpawnFailure::NotSpawned(failure.error))
            }
        })
    }

    async fn require_starting_lane(&self, attempt_id: &str) -> ForemandResult<LaneRecord> {
        let lane = self.require_lane(attempt_id).await?;
        if lane.state != LaneState::Starting {
            return Err(ForemandError::InvalidLaneState {
                attempt_id: lane.attempt_id,
                from: lane.state,
                to: LaneState::Running,
            });
        }
        Ok(lane)
    }

    async fn spawn_reserved_lane(
        self: &Arc<Self>,
        batch: &BatchLaunchEnv,
        record: &LaneRecord,
        planned: PlannedLane,
        prepared: PreparedLane,
    ) -> Result<LaunchEntry, LaunchFailure> {
        let PreparedLane {
            minted,
            workspace,
            files,
            provision,
            ..
        } = prepared;
        let lane = match self.require_starting_lane(&record.attempt_id).await {
            Ok(lane) => lane,
            Err(err) => {
                let tmpdir = files.and_then(|files| files.tmpdir);
                self.reclaim_tmpdir(tmpdir, record.account).await;
                return Err(LaunchFailure::Spawn(SpawnFailure::NotSpawned(err)));
            }
        };
        let route = planned.plan.resolved_route.route.clone();
        let (active, pid, port_base, cap_id) = self
            .prepare_and_spawn_lane(LaneSpawnRequest {
                lane: &lane,
                attempt_id: planned.id,
                workspace: &workspace,
                planned: planned.plan,
                files,
                minted: &minted,
                env: batch.base_env.clone(),
                activation: LaneActivation::Launch {
                    started_at: batch.started_at,
                },
                provision,
            })
            .await
            .map_err(LaunchFailure::Spawn)?;
        Ok(LaunchEntry {
            issue: record.issue,
            attempt_id: planned.id,
            attempt_num: record.attempt_num,
            account: record.account,
            route,
            state: active.state.as_str().to_owned(),
            workspace_path: workspace,
            pid: Some(pid),
            port_base: Some(port_base),
            capability_id: Some(cap_id),
        })
    }

    async fn rollback_starting_lane(
        &self,
        lane: &LaneRecord,
        rollback: StartRollback,
        tag: &str,
        failure: &SpawnFailure,
    ) -> String {
        let cause = failure.cause(tag);
        let rollback_error = self
            .rollback_written_start(lane, rollback, (tag, &cause), failure)
            .await
            .err()
            .map(|err| err.to_string());
        warn!(repo = %lane.repo, issue = lane.issue, attempt_id = %lane.attempt_id, stage = tag, %cause, ?rollback_error, "rolling back lane launch");
        cause
    }

    async fn rollback_written_start(
        &self,
        lane: &LaneRecord,
        rollback: StartRollback,
        (tag, cause): (&str, &str),
        failure: &SpawnFailure,
    ) -> ForemandResult<()> {
        if self.live_phase(&lane.attempt_id).await.is_some() {
            return Ok(());
        }
        if let Some((id, expiry)) = rollback.capability {
            self.revoke_cap(id, Some(expiry)).await;
        }
        let latest = self.core.store.get_lane(&lane.attempt_id).await?;
        let starting = match latest {
            Some(row) if row.state == LaneState::Starting => Some(row),
            Some(row) if !is_terminal_state(row.state) => return Ok(()),
            _ => None,
        };
        if let Some(row) = &starting
            && !self.stop_recorded_process(row).await
        {
            return Ok(());
        }
        if let Some(workspace) = rollback.workspace {
            self.try_reclaim_workspace(&workspace, lane.account).await;
        }
        if rollback.sweep_tmpdirs {
            self.sweep_orphaned_lane_tmpdirs(None, &lane.attempt_id, lane.account)
                .await;
        }
        if let Some(row) = starting {
            self.record_launch_rollback(&row, (tag, cause), failure)
                .await?;
        }
        Ok(())
    }

    async fn record_launch_rollback(
        &self,
        lane: &LaneRecord,
        (tag, cause): (&str, &str),
        failure: &SpawnFailure,
    ) -> ForemandResult<()> {
        let now = self.core.clock.now_unix();
        let transition = Self::after_failed_start(
            rollback_transition(lane, failure, cause.to_owned(), now),
            failure.stage(tag),
        );
        let notice = NoticeRecord {
            notice_id: format!("notice-launch-{}", lane.attempt_id),
            repo: lane.repo.clone(),
            kind: NoticeKind::Warning,
            message: format!(
                "Launch failed for issue #{} (attempt {}): {cause}",
                lane.issue, lane.attempt_id
            ),
            issue: Some(lane.issue),
            pr: None,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        };
        self.core
            .commit_event(notice_event(&notice), |event, _| {
                self.core.store.transition_failed_launch_with_notice(
                    &lane.attempt_id,
                    transition,
                    notice,
                    event,
                )
            })
            .await?;
        Ok(())
    }

    pub(super) async fn prepare_and_spawn_lane(
        self: &Arc<Self>,
        request: LaneSpawnRequest<'_>,
    ) -> Result<SpawnedMeta, SpawnFailure> {
        let LaneSpawnRequest {
            lane,
            attempt_id,
            workspace,
            planned,
            files,
            minted,
            env,
            activation,
            provision,
        } = request;
        let role = planned.role;
        let mut facts = generation_facts(&planned);
        facts.provision_ms = whole_ms(provision);
        let files = match files {
            Some(files) => files,
            None => self
                .create_local_lane_files(&lane.repo, &planned, lane.account, attempt_id)
                .await
                .map_err(SpawnFailure::NotSpawned)?,
        };
        let mut spec = SpawnSpec {
            attempt_id,
            repo: lane.repo.clone(),
            issue: lane.issue,
            account: lane.account,
            program: PathBuf::new(),
            args: Vec::new(),
            workspace_path: workspace.to_owned(),
            capability_token: Some(minted.token.expose_secret().to_owned()),
            env_allowlist: env,
            privilege: planned.privilege,
            output_limits: OutputLimits::default(),
            sandbox: None,
            stdin_bytes: None,
        };
        let route = &planned.resolved_route.route;
        let configured = self.configure_spawn_spec(&mut spec, planned.execution, route, &files);
        let tmpdir = files.tmpdir;
        if let Err(err) = configured {
            self.reclaim_tmpdir(tmpdir, lane.account).await;
            return Err(SpawnFailure::NotSpawned(err));
        }
        self.spawn_persist_and_attach(SpawnPreparation {
            spec,
            tmpdir,
            role,
            facts,
            minted,
            activation,
        })
        .await
    }

    fn configure_spawn_spec(
        &self,
        spec: &mut SpawnSpec,
        execution: PreparedLaneExecution,
        route: &str,
        files: &LaneFiles,
    ) -> ForemandResult<()> {
        let caches =
            resolve_lane_cache_directory(&self.core.config, spec.account, &spec.privilege)?;
        let cache_dir = caches.as_deref();
        if let Some(dir) = &files.tmpdir {
            spec.sandbox = self.build_lane_sandbox(&spec.workspace_path, dir, cache_dir)?;
        }
        let restricted = !matches!(spec.privilege, PrivilegeStrategy::CurrentUser);
        match execution {
            PreparedLaneExecution::ExplicitCommand { program, args } => {
                let lane_home = restricted
                    .then(|| resolve_lane_home(&spec.privilege))
                    .transpose()?;
                if let Some(home) = &lane_home {
                    prepend_lane_bin(&mut spec.env_allowlist, home);
                }
                if matches!(spec.privilege, PrivilegeStrategy::SudoOnce { .. }) {
                    spec.env_allowlist
                        .retain(|key, _| !key.eq_ignore_ascii_case("HOME"));
                }
                spec.env_allowlist
                    .insert("FOREMAN_ROUTE".to_owned(), route.to_owned());
                (spec.program, spec.args) =
                    if cache_dir.is_some() || (cfg!(target_os = "macos") && restricted) {
                        lane_exec_command(None, cache_dir, &program, args)?
                    } else {
                        (program, args)
                    };
                #[cfg(target_os = "macos")]
                if let Some(policy) = &mut spec.sandbox {
                    let home = match lane_home {
                        Some(home) => home,
                        None => resolve_lane_home(&spec.privilege)?,
                    };
                    let founder_home = restricted.then(std::env::home_dir).flatten();
                    append_lane_sandbox_read_denials(policy, &home, founder_home.as_deref())?;
                }
            }
            PreparedLaneExecution::NativeHarness(inv) => {
                Self::configure_harness_spawn(spec, *inv, route, (files, cache_dir))?;
            }
        }
        let brew_bin = Path::new(HOMEBREW_RUSTUP_BIN);
        apply_lane_toolchain_env(
            &mut spec.env_allowlist,
            cache_dir,
            (restricted && brew_bin.is_dir()).then_some(brew_bin),
        );
        Ok(())
    }

    fn configure_harness_spawn(
        spec: &mut SpawnSpec,
        inv: NativeHarnessInvocation,
        route: &str,
        (files, cache_dir): (&LaneFiles, Option<&Path>),
    ) -> ForemandResult<()> {
        let (tmpdir, (launcher_path, credential_home)) = files
            .tmpdir
            .as_deref()
            .zip(files.launcher.as_ref())
            .ok_or_else(|| ws_err("native harness requires a private tmpdir and launcher file"))?;
        let privilege = &spec.privilege;
        let credentials = model_credentials(&inv.target);
        let result_path = tmpdir.join(FOREMAN_RESULT_FILENAME);
        let fallback_home;
        let lane_home = match (privilege, credential_home.as_deref()) {
            (PrivilegeStrategy::CurrentUser, _) | (_, None) => {
                fallback_home = resolve_lane_home(privilege)?;
                &fallback_home
            }
            (_, Some(home)) => home,
        };
        let provider_credential_keys: Vec<_> = inv
            .provider_credential_keys
            .iter()
            .map(String::as_str)
            .collect();
        spec.env_allowlist = build_native_lane_env(
            AmbientLaneEnv {
                vars: std::mem::take(&mut spec.env_allowlist),
                provider_credential_keys: &provider_credential_keys,
            },
            route,
            &inv.target,
            privilege,
            NativeLaneEnvPaths {
                launcher_file: launcher_path,
                result_file: &result_path,
                tmpdir,
                lane_home: Some(lane_home),
            },
        );
        (spec.program, spec.args) = if credential_home.is_some()
            || cache_dir.is_some()
            || (cfg!(target_os = "macos") && !matches!(privilege, PrivilegeStrategy::CurrentUser))
        {
            lane_exec_command(
                credential_home.as_deref().map(|home| LaneCredentials {
                    home,
                    mode: credential_mode(&inv.target),
                    mappings: &credentials,
                }),
                cache_dir,
                &inv.program,
                inv.args,
            )?
        } else {
            (inv.program, inv.args)
        };
        #[cfg(target_os = "macos")]
        if let Some(policy) = &mut spec.sandbox {
            append_harness_sandbox_write_paths(policy, lane_home, inv.harness)?;
            let founder_home = (!matches!(privilege, PrivilegeStrategy::CurrentUser))
                .then(std::env::home_dir)
                .flatten();
            append_lane_sandbox_read_denials(policy, lane_home, founder_home.as_deref())?;
        }
        spec.stdin_bytes = inv.stdin_bytes;
        Ok(())
    }

    async fn commit_activation(
        &self,
        activation: SpawnedLaneActivation,
        settled: Option<OwedFollowUp>,
        event: NewEvent,
        now: i64,
    ) -> StoreResult<(ActivatedLane, i64, EventPruneStats)> {
        let store = &self.core.store;
        match settled {
            Some(settled) => {
                store
                    .activate_spawned_lane_settling_lanes(activation, settled, event, now)
                    .await
            }
            None => {
                store
                    .activate_spawned_lane_with_event(activation, event, now)
                    .await
            }
        }
    }

    async fn spawn_persist_and_attach(
        self: &Arc<Self>,
        prepared: SpawnPreparation<'_>,
    ) -> Result<SpawnedMeta, SpawnFailure> {
        let SpawnPreparation {
            spec,
            tmpdir,
            role,
            mut facts,
            minted,
            activation,
        } = prepared;
        let target = WatchTarget {
            phase: GenerationPhase::Live,
            attempt_id: spec.attempt_id,
            repo: spec.repo.clone(),
            issue: spec.issue,
            account: spec.account,
            cap_id: Some(minted.cap_id),
            cap_exp_unix: Some(minted.claims.exp_unix),
        };
        let key = target.attempt_id.to_string();
        let descriptor = SessionDescriptor {
            role: role.session_role(),
            repo: target.repo.clone(),
            target_id: key.clone(),
            harness: facts.harness,
            model: facts.model.clone(),
            session_id: Uuid::new_v4().to_string(),
            attachable: false,
        };
        let spawning = Instant::now();
        let spawned = match self.spawn_marked(spec, descriptor, minted).await {
            Ok(spawned) => spawned,
            Err(failure) => {
                self.reclaim_tmpdir(tmpdir, target.account).await;
                return Err(failure);
            }
        };
        let started = tokio::time::Instant::now();
        facts.spawn_ms = whole_ms(spawning.elapsed());
        facts.started_at_ms = self.now_ms();
        let now = self.core.clock.now_unix();
        let (event, route_update, attempt_spent, settled) = activation.event(&target, now);
        let pid = spawned.identity.pid;
        let port_base = spawned.port_lease.base_port();
        let activation = activation_record(&spawned, (key, now), minted, route_update, &facts);
        let activated = match self
            .core
            .commit_event(event, |row, now| {
                self.commit_activation(activation, settled, row, now)
            })
            .await
        {
            Ok((activated, _)) => activated,
            Err(err) => {
                self.settle_failed_activation(target, spawned, tmpdir).await;
                return Err(SpawnFailure::Spawned(err));
            }
        };
        let output = (
            spawned.output_rx,
            spawned.output_tail,
            spawned.output_drained,
        );
        let output_pump =
            self.output_pump(&target, &activated, (facts, minted, attempt_spent), output);
        self.attach_generation(GenerationAttachment {
            target,
            identity: spawned.identity,
            port_lease: Some(spawned.port_lease),
            tmpdir,
            exit_rx: spawned.exit_rx,
            bound: Some(BoundGeneration {
                generation: activated.generation,
                started: Some(started),
                first_observed_pr_ms: None,
            }),
            output_pump: Some(output_pump),
        })
        .await;
        Ok((activated.lane, pid, port_base, minted.cap_id))
    }

    /// Starts the generation's log and prepares the pump that feeds it.
    fn output_pump(
        &self,
        target: &WatchTarget,
        activated: &ActivatedLane,
        (facts, minted, attempt_spent): (NewLaneGeneration, &MintedLaneCapability, bool),
        (output_rx, tail, drained): LaneOutput,
    ) -> OutputPumpConfig {
        let harness = facts.harness;
        let started_at_ms = facts.started_at_ms;
        let occupancy = OccupancyFeed::new(facts.context_window_tokens);
        let start = CaptureStart {
            attempt_id: target.attempt_id,
            repo: target.repo.clone(),
            issue: target.issue,
            generation: activated.generation,
            facts,
            pruned_through: activated.pruned_through,
            secrets: Arc::new(SecretScrubber::new([minted.token.expose_secret()])),
        };
        OutputPumpConfig {
            output_rx,
            tail: tail.clone(),
            capture: self.lane_logs.start(start, started_at_ms),
            login_check: harness.map(|harness| LoginCheck {
                harness,
                tail,
                drained,
                attempt_spent,
            }),
            active_harness: harness,
            occupancy,
            previous_thread: activated.lane.thread_id.clone(),
            expected_route: activated.lane.route.clone(),
            expected_capability_id: minted.cap_id.to_string(),
        }
    }

    async fn spawn_marked(
        &self,
        spec: SpawnSpec,
        descriptor: SessionDescriptor,
        minted: &MintedLaneCapability,
    ) -> Result<SpawnedLane, SpawnFailure> {
        self.core
            .store
            .mark_lane_spawn_with_capability(&descriptor.target_id, Some(stored_capability(minted)))
            .await
            .map_err(|err| SpawnFailure::NotSpawned(err.into()))?;
        let (handle, process) = self
            .session_transport
            .start(
                descriptor,
                SessionRequest::Lane {
                    runtime: self.runtime.as_ref(),
                    spec,
                },
            )
            .await
            .map_err(|err| match err {
                RuntimeError::AfterSpawn { .. } => SpawnFailure::Spawned(err.into()),
                _ => SpawnFailure::NotSpawned(err.into()),
            })?;
        let SessionProcess::Lane(spawned) = process else {
            return Err(SpawnFailure::NotSpawned(
                RuntimeError::InvalidConfig {
                    reason: "expected a lane session".into(),
                }
                .into(),
            ));
        };
        tracing::info!(
            session = ?handle.descriptor,
            pid = spawned.identity.pid,
            "lane session started"
        );
        Ok(spawned)
    }

    async fn settle_failed_activation(
        self: &Arc<Self>,
        mut target: WatchTarget,
        spawned: SpawnedLane,
        tmpdir: Option<PathBuf>,
    ) {
        let identity = spawned.identity;
        let Err(stop_err) = self.stop_one(identity, StopAction::Kill).await else {
            drop(spawned);
            self.reclaim_tmpdir(tmpdir, target.account).await;
            return;
        };
        let attempt_id = target.attempt_id;
        warn!(%attempt_id, pid = identity.pid, error = %stop_err, "failed to kill lane after activation failed; supervising until exit");
        if let Some(cap) = target.cap_id {
            self.revoke_cap(cap, target.cap_exp_unix).await;
        }
        target.phase = self
            .record_interrupted_generation(attempt_id, &spawned)
            .await;
        self.attach_generation(GenerationAttachment {
            target,
            identity,
            port_lease: Some(spawned.port_lease),
            tmpdir,
            exit_rx: spawned.exit_rx,
            bound: None,
            output_pump: None,
        })
        .await;
    }

    async fn record_interrupted_generation(
        &self,
        attempt_id: Uuid,
        spawned: &SpawnedLane,
    ) -> GenerationPhase {
        let identity = spawned.identity;
        let port_base = spawned.port_lease.base_port();
        let pending_port_base = self.core.store.record_lane_process(
            &attempt_id.to_string(), identity.pid, i64::try_from(identity.start_time_ns).ok(), port_base,
        ).await.inspect_err(|err| {
            warn!(%attempt_id, pid = identity.pid, error = %err, "failed to record surviving lane process");
        }).is_err().then_some(port_base);
        GenerationPhase::Interrupted { pending_port_base }
    }

    async fn provision_launch_workspace(
        &self,
        ws_dest: &Path,
        cow_ctx: Option<GitCowContext>,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(PathBuf, CheckoutTimings)> {
        let (ws_root, ws_dest, prep, priv_copy) = (
            self.reclaimer.workspaces_root().to_path_buf(),
            ws_dest.to_path_buf(),
            Arc::clone(&self.workspace_access),
            privilege.clone(),
        );
        tokio::task::spawn_blocking(move || {
            match fs::symlink_metadata(&ws_dest) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(ws_err(format!(
                        "workspace {} already exists",
                        ws_dest.display()
                    )));
                }
                Err(source) => {
                    return Err(ForemandError::IoPath {
                        path: ws_dest.clone(),
                        source,
                    });
                }
            }
            let (dest, timings) = if let Some(ctx) = cow_ctx {
                clone_launch_checkout(&ctx, &ws_dest, &ws_root)?
            } else {
                fs::create_dir_all(&ws_dest).map_err(|source| ForemandError::IoPath {
                    path: ws_dest.clone(),
                    source,
                })?;
                (ws_dest, CheckoutTimings::default())
            };
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o700));
            if let Err(err) = prep.prepare_workspace_access(&dest, &ws_root, &priv_copy) {
                let _ = fs::remove_dir_all(&dest);
                return Err(err);
            }
            Ok((dest, timings))
        })
        .await
        .map_err(|e| ForemandError::TaskJoin(e.to_string()))?
    }
    async fn provision_private_tmpdir(
        &self,
        tmpdir: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<PathBuf> {
        let (ws_root, tmp_dest, prep, priv_copy) = (
            self.reclaimer.workspaces_root().to_path_buf(),
            tmpdir.to_path_buf(),
            Arc::clone(&self.workspace_access),
            privilege.clone(),
        );
        tokio::task::spawn_blocking(move || -> ForemandResult<PathBuf> {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&tmp_dest)
                .map_err(|source| {
                    let occupied = source.kind() == io::ErrorKind::AlreadyExists;
                    let err = ForemandError::IoPath {
                        path: tmp_dest.clone(),
                        source,
                    };
                    if occupied {
                        ForemandError::WorkspaceEntryExists(Box::new(err))
                    } else {
                        err
                    }
                })?;
            if let Err(err) = prep.prepare_workspace_access(&tmp_dest, &ws_root, &priv_copy) {
                let _ = fs::remove_dir_all(&tmp_dest);
                return Err(err);
            }
            Ok(tmp_dest)
        })
        .await
        .map_err(|e| ForemandError::TaskJoin(e.to_string()))?
    }

    pub(super) async fn lane_files_request(
        &self,
        repo: &str,
        execution: &PreparedLaneExecution,
        account: LaneAccount,
        attempt_id: Uuid,
    ) -> ForemandResult<LaneFilesRequest> {
        let launcher = match execution {
            PreparedLaneExecution::NativeHarness(inv) => {
                let declaration = self
                    .core
                    .store
                    .get_repo(repo)
                    .await?
                    .and_then(|repo| repo.config_yaml);
                Some(launcher_request(inv, declaration.as_deref())?)
            }
            PreparedLaneExecution::ExplicitCommand { .. } => None,
        };
        let tmpdirs = if launcher.is_some() || self.core.config.seatbelt_write_fence {
            let parent = self.reclaimer.workspaces_root().join(account_dir(account));
            let prefix = lane_tmp_prefix(attempt_id);
            let first = Uuid::new_v4().as_bytes()[0];
            (0..3)
                .map(|n| parent.join(format!("{prefix}{:02x}", first.wrapping_add(n))))
                .collect()
        } else {
            Vec::new()
        };
        Ok(LaneFilesRequest { tmpdirs, launcher })
    }

    async fn create_local_lane_files(
        &self,
        repo: &str,
        planned: &PlannedIssueLaunch,
        account: LaneAccount,
        attempt_id: Uuid,
    ) -> ForemandResult<LaneFiles> {
        let request = self
            .lane_files_request(repo, &planned.execution, account, attempt_id)
            .await?;
        let privilege = &planned.privilege;
        let tmpdir = {
            let lock = self
                .lane_tmpdir_locks
                .get((account, lane_tmp_prefix(attempt_id)));
            let _guard = lock.lock().await;
            self.provision_first_unused_tmpdir(&request.tmpdirs, privilege)
                .await?
        };
        let launcher = match (&tmpdir, request.launcher) {
            (Some(dir), Some(launcher)) => {
                match self
                    .write_launcher_file_async(dir, launcher, privilege)
                    .await
                {
                    Ok(launcher) => Some(launcher),
                    Err(err) => {
                        self.reclaim_tmpdir(tmpdir, account).await;
                        return Err(err);
                    }
                }
            }
            _ => None,
        };
        Ok(LaneFiles {
            tmpdir,
            launcher,
            ..LaneFiles::default()
        })
    }

    async fn provision_first_unused_tmpdir(
        &self,
        candidates: &[PathBuf],
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<Option<PathBuf>> {
        let mut occupied = None;
        for path in candidates {
            match self.provision_private_tmpdir(path, privilege).await {
                Err(err @ ForemandError::WorkspaceEntryExists(_)) => occupied = Some(err),
                result => return result.map(Some),
            }
        }
        occupied.map_or(Ok(None), Err)
    }

    async fn write_launcher_file_async(
        &self,
        dir: &Path,
        launcher: LauncherRequest,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        let (ws_root, dir_owned, prep, priv_copy) = (
            self.reclaimer.workspaces_root().to_path_buf(),
            dir.to_path_buf(),
            Arc::clone(&self.workspace_access),
            privilege.clone(),
        );
        tokio::task::spawn_blocking(move || {
            prep.write_launcher_file(&dir_owned, &launcher, &ws_root, &priv_copy)
        })
        .await
        .map_err(|e| ForemandError::TaskJoin(e.to_string()))?
    }

    fn build_lane_sandbox(
        &self,
        ws_path: &Path,
        tmpdir: &Path,
        cache_dir: Option<&Path>,
    ) -> ForemandResult<Option<SandboxPolicy>> {
        #[cfg(target_os = "macos")]
        {
            if !self.core.config.seatbelt_write_fence {
                return Ok(None);
            }
            let mut policy = SandboxPolicy::new(ws_path, tmpdir)
                .with_allowed_unix_socket(foreman_protocol::RUN_DIR);
            if let Some(ref lane_sock) = self.core.config.lane_socket_path {
                policy = policy.with_allowed_unix_socket(lane_sock);
            }
            if let Some(dir) = cache_dir {
                policy = policy.with_extra_write_path(dir);
            }
            Ok(Some(policy))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (ws_path, tmpdir, cache_dir);
            if self.core.config.seatbelt_write_fence {
                return Err(ForemandError::InvalidConfig {
                    reason: "seatbelt_write_fence is only supported on macOS".to_owned(),
                });
            }
            Ok(None)
        }
    }
}

fn launcher_request(
    inv: &NativeHarnessInvocation,
    declaration: Option<&str>,
) -> ForemandResult<LauncherRequest> {
    let launcher = PairLauncherFile {
        declaration_identity: declaration.map(declaration_identity),
        ..inv.launcher_file.clone()
    };
    let mut contents = serde_json::to_string_pretty(&launcher)?;
    contents.push('\n');
    Ok(LauncherRequest {
        filename: PAIR_LAUNCHER_FILENAME.to_owned(),
        contents,
        credential_keys: model_credentials(&inv.target)
            .into_iter()
            .map(|(key, _)| key.to_owned())
            .collect(),
        credential_mode: credential_mode(&inv.target),
    })
}

const fn credential_mode(target: &LaneRouteTarget) -> CredentialMode {
    match target {
        LaneRouteTarget::Primary { .. } => CredentialMode::Optional,
        LaneRouteTarget::ProviderRoute { .. } => CredentialMode::Required,
    }
}

fn rollback_transition(
    lane: &LaneRecord,
    failure: &SpawnFailure,
    exit_cause: String,
    ended_at: i64,
) -> LaneTransition {
    if matches!(failure, SpawnFailure::NotSpawned(_)) && lane.pid.is_none() {
        LaneTransition::RetiredWithoutProcess {
            exit_cause,
            ended_at,
        }
    } else {
        LaneTransition::Exited {
            exit_cause: Some(exit_cause),
            ended_at,
            pr_number: None,
        }
    }
}

pub(super) fn lane_env(
    cfg: &DaemonConfig,
    env: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env_allowlist = cfg.default_lane_env.clone();
    env_allowlist.extend(env);
    env_allowlist.insert(
        FOREMAN_DAEMON_UID_ENV.to_owned(),
        nix::unistd::geteuid().to_string(),
    );
    env_allowlist.remove("FOREMAN_SOCKET");
    if let Some(ref lane_sock) = cfg.lane_socket_path {
        env_allowlist.insert("FOREMAN_SOCKET".to_owned(), lane_sock.display().to_string());
    }
    for key in [
        "FOREMAN_RESUME_REASON",
        "FOREMAN_RESUME_THREAD_ID",
        "FOREMAN_RESUME_PR",
        "FOREMAN_CONFLICTING_FILES",
    ] {
        env_allowlist.remove(key);
    }
    env_allowlist
}

fn stored_capability(minted: &MintedLaneCapability) -> LaneCapability {
    LaneCapability::of_token(
        minted.cap_id.to_string(),
        minted.token.expose_secret(),
        minted.claims.exp_unix,
    )
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1e3
}

fn whole_ms(elapsed: Duration) -> Option<u64> {
    u64::try_from(elapsed.as_millis()).ok()
}

/// What the planned process executes. The caller adds its times.
fn generation_facts(planned: &PlannedIssueLaunch) -> NewLaneGeneration {
    let ResolvedRoute {
        account,
        failed_over,
        ..
    } = planned.resolved_route;
    let target = match &planned.execution {
        PreparedLaneExecution::NativeHarness(inv) => Some(&inv.target),
        PreparedLaneExecution::ExplicitCommand { .. } => None,
    };
    let provider = match target {
        Some(LaneRouteTarget::ProviderRoute { route, .. }) => Some(&route.entry),
        _ => None,
    };
    let limit = |tokens: Option<u64>| tokens.filter(|&tokens| i64::try_from(tokens).is_ok());
    NewLaneGeneration {
        role: target.map(|_| planned.role.generation_role()),
        route: match account {
            _ if failed_over => GenerationRoute::Fallback,
            LaneAccount::Primary => GenerationRoute::Primary,
            LaneAccount::Routed => GenerationRoute::Routed,
        },
        account,
        harness: target.map(LaneRouteTarget::harness),
        provider: target.and_then(|target| target.provider().map(str::to_owned)),
        model: target.map(|target| target.model().to_owned()),
        effort: target.and_then(|target| target.effort().map(str::to_owned)),
        started_at_ms: 0,
        provision_ms: None,
        spawn_ms: None,
        context_window_tokens: limit(provider.and_then(|entry| entry.context_window_tokens)),
        auto_compact_tokens: limit(provider.and_then(|entry| entry.auto_compact_window_tokens)),
    }
}

fn activation_record(
    spawned: &SpawnedLane,
    (attempt_id, now): (String, i64),
    minted: &MintedLaneCapability,
    route_update: Option<RoutePersistUpdate>,
    facts: &NewLaneGeneration,
) -> SpawnedLaneActivation {
    SpawnedLaneActivation {
        generation: facts.clone(),
        pid: spawned.identity.pid,
        start_time_ns: i64::try_from(spawned.identity.start_time_ns).ok(),
        capability: stored_capability(minted),
        route_update,
        lease: PortLeaseRecord {
            slot: spawned.port_lease.slot(),
            attempt_id,
            port_base: spawned.port_lease.base_port(),
            port_count: spawned.port_lease.count(),
            leased_at: format_rfc3339_utc(now),
        },
    }
}

impl GitCowContext {
    fn checkout(&self) -> RestrictedGitCheckout<'_> {
        RestrictedGitCheckout {
            base_tree: &self.base_tree,
            mirror_path: &self.mirror_path,
            origin_url: &self.origin_url,
            base_sha: &self.base_sha,
        }
    }
}

fn clone_launch_checkout(
    ctx: &GitCowContext,
    workspace: &Path,
    root: &Path,
) -> ForemandResult<(PathBuf, CheckoutTimings)> {
    let clone = provision_workspace(&ctx.base_tree, workspace, &ProvisionOptions::new(root))
        .map_err(|err| ws_err(format!("clone/writable (workspace copy): {err}")))?;
    let setup = Instant::now();
    let result = init_git_checkout_with(
        ctx.checkout(),
        &clone.destination.join(".git"),
        &clone.destination,
        |_, args| isolated_git(&clone.destination, args),
    );
    if let Err(err) = result {
        let _ = fs::remove_dir_all(&clone.destination);
        return Err(err);
    }
    let timings = CheckoutTimings {
        clone: clone.clone_time,
        mode_restore: clone.mode_restore_time,
        git_setup: setup.elapsed(),
    };
    Ok((clone.destination, timings))
}

fn isolated_git(cwd: &Path, args: &[&str]) -> StdCommand {
    let mut command = StdCommand::new("git");
    command
        .current_dir(cwd)
        .env_clear()
        .envs(
            ["PATH", "HOME", "TMPDIR"]
                .into_iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .envs([
            ("LC_ALL", "C"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_NO_REPLACE_OBJECTS", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ])
        .stdin(Stdio::null())
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args);
    command
}

#[cfg(test)]
mod tests {
    use foreman_git::BaseTreeManager;
    use foreman_runtime::LocalPosixRuntime;
    use foreman_store::test_support::{TempStore, starting_lane};
    use foreman_test_support::{FixedClock, TestGitRepo};

    use crate::{DaemonCore, InMemoryBrokerClient, LaneIdentityPolicy, SidecarEndpoints};

    use super::*;

    #[tokio::test]
    async fn explicit_lane_spawn_uses_only_its_account_cache_directory() {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cache_root = root.join("caches");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(&cache_root).unwrap();
        fs::set_permissions(&cache_root, fs::Permissions::from_mode(0o755)).unwrap();
        for account in [LaneAccount::Primary, LaneAccount::Routed] {
            let account_dir = cache_root.join(account.as_str());
            fs::create_dir(&account_dir).unwrap();
            fs::set_permissions(&account_dir, fs::Permissions::from_mode(0o711)).unwrap();
        }
        let store = TempStore::open().unwrap();
        let mut cfg = DaemonConfig::in_dir(store.path().parent().unwrap());
        cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
        cfg.caches_root = Some(cache_root.clone());
        cfg.seatbelt_write_fence = cfg!(target_os = "macos");
        let clock = FixedClock::arc(1_700_000_000);
        let core = DaemonCore::new(
            cfg,
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::with_clock(clock.clone())),
            clock,
            SidecarEndpoints::in_dir(store.path().parent().unwrap()),
        )
        .unwrap();
        let runtime = Arc::new(LocalPosixRuntime::with_defaults().unwrap());
        let lifecycle = LaneLifecycle::new(Arc::new(core), runtime, None, None, None).unwrap();
        let files = LaneFiles {
            tmpdir: Some(root.join("lane-tmp")),
            ..LaneFiles::default()
        };
        for account in [LaneAccount::Primary, LaneAccount::Routed] {
            let mut spec = SpawnSpec {
                attempt_id: Uuid::new_v4(),
                repo: "acme/app".to_owned(),
                issue: 1,
                account,
                program: PathBuf::new(),
                args: Vec::new(),
                workspace_path: root.join("workspace"),
                capability_token: None,
                env_allowlist: BTreeMap::from([(
                    "CARGO_HOME".to_owned(),
                    "/wrong/cache".to_owned(),
                )]),
                privilege: PrivilegeStrategy::CurrentUser,
                output_limits: OutputLimits::default(),
                sandbox: None,
                stdin_bytes: None,
            };
            let execution = PreparedLaneExecution::ExplicitCommand {
                program: PathBuf::from("cargo"),
                args: vec!["test".to_owned()],
            };
            lifecycle
                .configure_spawn_spec(&mut spec, execution, "codex", &files)
                .unwrap();
            let cache_dir = cache_root.join(account.as_str());
            assert_eq!(
                spec.env_allowlist["CARGO_HOME"],
                cache_dir.join("cargo").to_str().unwrap()
            );
            assert_eq!(
                spec.env_allowlist["RUSTUP_HOME"],
                cache_dir.join("rustup").to_str().unwrap()
            );
            assert_eq!(
                spec.env_allowlist["GOCACHE"],
                cache_dir.join("gocache").to_str().unwrap()
            );
            assert_eq!(
                spec.env_allowlist["GOMODCACHE"],
                cache_dir.join("gomodcache").to_str().unwrap()
            );
            for key in ["PNPM_HOME", "npm_config_store_dir"] {
                assert_eq!(
                    spec.env_allowlist[key],
                    cache_dir.join("pnpm-store").to_str().unwrap()
                );
            }
            assert_eq!(
                spec.args,
                [
                    "lane-exec",
                    "--cache-dir",
                    cache_dir.to_str().unwrap(),
                    "--",
                    "cargo",
                    "test"
                ]
            );
            if cfg!(target_os = "macos") {
                assert_eq!(spec.sandbox.unwrap().extra_write_paths, [cache_dir]);
            } else {
                assert!(spec.sandbox.is_none());
            }
        }
    }

    #[tokio::test]
    async fn mint_lane_capability_uses_configured_ttl() {
        let now = 1_700_000_000;
        let ttl_secs = 7_200;
        let store = TempStore::open().unwrap();
        let mut cfg = DaemonConfig::in_dir(store.path().parent().unwrap());
        cfg.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
        cfg.lane_capability_ttl_secs = ttl_secs;
        let clock = FixedClock::arc(now);
        let broker = Arc::new(InMemoryBrokerClient::with_clock(clock.clone()));
        let core = DaemonCore::new(
            cfg,
            store.store().clone(),
            broker,
            clock,
            SidecarEndpoints::in_dir(store.path().parent().unwrap()),
        )
        .unwrap();
        let runtime = Arc::new(LocalPosixRuntime::with_defaults().unwrap());
        let lifecycle = LaneLifecycle::new(Arc::new(core), runtime, None, None, None).unwrap();
        let attempt_id = Uuid::new_v4();
        let lane = starting_lane(&attempt_id.to_string(), "acme/app", 1, 1);

        let minted = lifecycle
            .mint_lane_cap(&lane, attempt_id, None)
            .await
            .unwrap();

        assert_eq!(minted.claims.exp_unix, now + ttl_secs);
    }

    #[test]
    fn isolated_git_skips_repository_hooks() {
        let repo = TestGitRepo::empty();
        repo.commit_file("README.md", b"base\n", "base");
        repo.write_exec_file(
            ".git/hooks/reference-transaction",
            b"#!/bin/sh\n: > \"$0.ran\"\n",
        );

        let status = isolated_git(&repo.work_dir, &["update-ref", "refs/heads/probe", "HEAD"])
            .status()
            .unwrap();

        assert!(status.success());
        assert!(
            !repo
                .work_dir
                .join(".git/hooks/reference-transaction.ran")
                .exists()
        );
    }

    #[test]
    fn a_launch_checkout_keeps_its_workspace_only_when_git_succeeds() {
        let repo = TestGitRepo::empty();
        let base_sha = repo.commit_file("README.md", b"base\n", "base");
        repo.push_ref("main");
        let root = repo.root().canonicalize().unwrap();
        let base_tree = root.join("base");
        let workspaces = root.join("workspaces");
        fs::create_dir(&base_tree).unwrap();
        fs::create_dir(&workspaces).unwrap();

        for (name, sha, succeeds) in [("ready", base_sha, true), ("failed", "0".repeat(40), false)]
        {
            let context = GitCowContext {
                mirror_path: root.join("origin.git"),
                base_tree: base_tree.clone(),
                _base_pin: BaseTreeManager::new(&root)
                    .pin_base_tree(&RepoSlug::parse("acme/app").unwrap(), &sha)
                    .unwrap(),
                base_sha: sha,
                origin_url: "https://github.com/acme/app.git".to_owned(),
                base_cache_hit: true,
                base_refresh: Duration::ZERO,
            };
            let workspace = workspaces.join(name);

            let result = clone_launch_checkout(&context, &workspace, &workspaces);

            assert_eq!(result.is_ok(), succeeds, "{name}: {result:?}");
            assert_eq!(workspace.exists(), succeeds, "{name}");
        }
    }
}
