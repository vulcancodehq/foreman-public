use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_contract::config::parse_config;
use foreman_contract::goal::{GoalInput, positive_under_roots};
use foreman_contract::health::{MainHealth, health_policy, main_health};
use foreman_git::RepoSlug;
use foreman_ipc::{
    BoxFuture as IpcBoxFuture, PeerAuthenticator, PeerCredentials, RpcAction, RpcConnection,
    RpcHandler, serve_unix_rpc_with_authenticator,
};
use foreman_protocol::observability::LiveOccupancy;
use foreman_protocol::{
    AuthorityAction, AuthorityDecisionKind, AuthorityReadinessParams, AuthorityReadinessProfile,
    AuthorityReadinessResult, AuthorityRefusalEntry, AuthorityShowParams, ERR_SHUTTING_DOWN,
    LaneState, LaunchParams, LaunchQueueCancelParams, LaunchQueueParams, MAX_STOP_GRACE_MS,
    ParkArmedParams, ReconcileParams, RegisterRepoParams, RepoScopeParams, ResumeParams, RpcError,
    RpcRequest, SidecarHealthState, StatusParams, StopParams, VerifyParams, WireStopAction,
    parse_empty_params, resolve_lane_selector,
};
use foreman_runtime::StopAction;
use foreman_store::snapshots::{PullStatusSnapshot, RepoSnapshot, StatusSnapshot};
use foreman_store::{
    LaneRecord, NoticeRecord, RateLimitRecord, RepoRecord, StoredMainHealthCommit,
    is_active_lane_state,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::warn;
use uuid::Uuid;

use super::events::{handle_events_subscribe_conn, parse_subscribe_params};
use super::observability::dispatch_observability;
use super::slots::{handle_governor_unary, handle_slot_acquire_conn, handle_slot_unary};
use super::{
    ipc_server_config, map_err, map_serve_result, parse, respond, to_rpc_json, unknown_op,
    wait_for_shutdown,
};
use crate::admin::{dispatch_admin_unary, handle_authority_readiness, handle_authority_show};
use crate::check::dispatch_check_unary;
use crate::core::wakes::{Wake, WakeCause, WakeKey};
use crate::core::{AdmissionTrigger, DaemonCore, LoadedRepoState, RefinementProgress};
use crate::daemon::CatchupCoordinator;
use crate::error::{
    ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_NOT_IMPLEMENTED, ForemandError,
    ForemandResult,
};
use crate::ingress::{decode_required_checks, pull_verification_gates};
use crate::lifecycle::{LaneLifecycle, ResumeLaneRequest};
use crate::measure::dispatch_measure_unary;
use crate::ops::dispatch_parity_unary;
use crate::peer::{BoundUnixListener, FounderPeerPolicy, bind_founder_unix_listener};
use crate::refine::dispatch_refine_unary;
use crate::sidecar::{main_commits_from_stored, watch_commits};
use crate::snapshot_builder::{ComputedRepoPlan, parse_goal_param};
use crate::tracker_ops::{dispatch_tracker_unary, norm_repo};

struct FounderRpcHandler {
    shutdown: watch::Receiver<bool>,
    core: Arc<DaemonCore>,
    founder_policy: FounderPeerPolicy,
    catchup: Option<Arc<CatchupCoordinator>>,
    lifecycle: Option<Arc<LaneLifecycle>>,
}

impl RpcHandler for FounderRpcHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        if self.founder_policy.is_allowed(peer) {
            Ok(())
        } else {
            Err(RpcError::new(
                ERR_FORBIDDEN,
                format!(
                    "peer uid {} is not founder uid {}",
                    peer.uid,
                    self.founder_policy.expected_uid()
                ),
            ))
        }
    }

    fn handle_request<'a>(
        &'a self,
        _peer: PeerCredentials,
        mut req: RpcRequest,
        conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        Box::pin(async move {
            let params = req.params.take();
            let op = req.op().unwrap_or("");
            match op {
                "events.subscribe" => {
                    let params = match parse_subscribe_params(params) {
                        Ok(params) => params,
                        Err(err) => return respond(req.id, Err(err)),
                    };
                    handle_events_subscribe_conn(req.id, params, &self.core, None, conn).await;
                    RpcAction::Close
                }
                "slot.acquire" => {
                    handle_slot_acquire_conn(req.id, params, &self.core, conn, None).await
                }
                _ => {
                    if needs_boot_sync(op, &params)
                        && let Err(err) = self.wait_for_boot_sync(op, &params).await
                    {
                        let err = if op == "bootstrap.startup" {
                            startup_error("bootstrap", err)
                        } else {
                            err
                        };
                        return respond(req.id, Err(err));
                    }
                    if is_goal_scoped_read(op, &params)
                        && let Err(err) = self.wait_for_relations(&params).await
                    {
                        return respond(req.id, Err(err));
                    }
                    let result = Box::pin(dispatch_unary(
                        &self.core,
                        self.lifecycle.as_ref(),
                        op,
                        params,
                    ))
                    .await;
                    if let (Some(catchup), Ok(result)) = (&self.catchup, &result)
                        && let Some(repo) = registered_repo(op, result)
                    {
                        catchup.queue_registered(repo);
                    }
                    respond(req.id, result)
                }
            }
        })
    }
}

fn needs_boot_sync(op: &str, params: &Value) -> bool {
    matches!(
        op,
        "launch" | "launch.queue" | "bootstrap" | "bootstrap.startup" | "lint"
    ) || is_goal_scoped_read(op, params)
}

/// Reads that need the issue relations, which a sync loads. Without a goal they answer from local
/// state at once.
fn is_goal_scoped_read(op: &str, params: &Value) -> bool {
    matches!(
        op,
        "plan" | "reconcile" | "refine.next" | "refine.brief" | "handover.generate"
    ) && params.get("goal").is_some_and(|goal| !goal.is_null())
}

/// The repository that a successful command registered, or registered again.
fn registered_repo<'a>(op: &str, result: &'a Value) -> Option<&'a str> {
    match op {
        "repo.register" => result["repo"]["repo"].as_str(),
        "repo.init" if result["registered"] == true && result["dry_run"] == false => {
            result["repo"].as_str()
        }
        _ => None,
    }
}

impl FounderRpcHandler {
    async fn wait_for_relations(&self, params: &Value) -> Result<(), RpcError> {
        let Some(repo) = params.get("repo").and_then(Value::as_str) else {
            return Ok(());
        };
        tokio::select! {
            biased;
            () = wait_for_shutdown(self.shutdown.clone()) => {
                Err(RpcError::new(ERR_SHUTTING_DOWN, "daemon is shutting down"))
            }
            () = self.core.relations_settled(repo) => Ok(()),
        }
    }

    /// `lint` also needs the startup sync to have succeeded, because it would report an unsynced
    /// ledger as findings.
    async fn wait_for_boot_sync(&self, op: &str, params: &Value) -> Result<(), RpcError> {
        let Some(catchup) = &self.catchup else {
            return Ok(());
        };
        let mut boot_sync = catchup.boot_sync();
        let repo = params
            .get("repo")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        let repo = repo.as_deref();
        if boot_sync.borrow().is_pending(repo) {
            let ended = tokio::select! {
                biased;
                () = wait_for_shutdown(self.shutdown.clone()) => false,
                result = boot_sync.wait_for(|boot| !boot.is_pending(repo)) => result.is_ok(),
            };
            if *self.shutdown.borrow() {
                return Err(RpcError::new(ERR_SHUTTING_DOWN, "daemon is shutting down"));
            }
            if !ended {
                return Err(RpcError::new(
                    ERR_INTERNAL,
                    "startup sync ended before admission was ready",
                ));
            }
        }
        if op == "lint"
            && let Some(reason) = boot_sync.borrow().failure(repo)
        {
            return Err(RpcError::new(
                ERR_INTERNAL,
                format!("startup sync has not succeeded: {reason}"),
            ));
        }
        Ok(())
    }
}

/// Founder-only (`0600`) Unix-domain socket JSON-RPC server.
pub struct RpcServer {
    socket_path: PathBuf,
    bound: BoundUnixListener,
    core: Arc<DaemonCore>,
    authenticator: Arc<dyn PeerAuthenticator>,
    founder_policy: FounderPeerPolicy,
    catchup: Option<Arc<CatchupCoordinator>>,
    lifecycle: Option<Arc<LaneLifecycle>>,
}

impl RpcServer {
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        core: Arc<DaemonCore>,
        authenticator: Arc<dyn PeerAuthenticator>,
        founder_policy: FounderPeerPolicy,
    ) -> ForemandResult<Self> {
        let socket_path = socket_path.into();
        let bound = bind_founder_unix_listener(&socket_path)?;
        Ok(Self::from_bound(
            socket_path,
            bound,
            core,
            authenticator,
            founder_policy,
        ))
    }

    pub fn from_bound(
        socket_path: impl Into<PathBuf>,
        bound: BoundUnixListener,
        core: Arc<DaemonCore>,
        authenticator: Arc<dyn PeerAuthenticator>,
        founder_policy: FounderPeerPolicy,
    ) -> Self {
        Self {
            socket_path: socket_path.into(),
            bound,
            core,
            authenticator,
            founder_policy,
            catchup: None,
            lifecycle: None,
        }
    }

    /// `catchup` is absent when this daemon does not sync with GitHub.
    pub(crate) fn with_catchup(mut self, catchup: Option<Arc<CatchupCoordinator>>) -> Self {
        self.catchup = catchup;
        self
    }

    pub fn with_lifecycle(mut self, lifecycle: Arc<LaneLifecycle>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn serve(self, shutdown: watch::Receiver<bool>) -> io::Result<()> {
        let (listener, _cleanup) = self.bound.into_parts();
        let cfg = ipc_server_config(&self.core.config);
        let handler = Arc::new(FounderRpcHandler {
            core: self.core,
            founder_policy: self.founder_policy,
            catchup: self.catchup,
            shutdown: shutdown.clone(),
            lifecycle: self.lifecycle,
        });
        let res = serve_unix_rpc_with_authenticator(
            listener,
            cfg,
            handler,
            self.authenticator,
            wait_for_shutdown(shutdown),
        )
        .await;
        drop(_cleanup);
        map_serve_result(res)
    }
}

fn require_lifecycle<'a>(
    lifecycle: Option<&'a Arc<LaneLifecycle>>,
    op: &str,
) -> Result<&'a Arc<LaneLifecycle>, RpcError> {
    lifecycle
        .ok_or_else(|| RpcError::new(ERR_NOT_IMPLEMENTED, format!("lifecycle op {op} not wired")))
}

/// What a founder command may have changed by the time it returns, even with an error.
enum Affected {
    Nothing,
    Repos(Vec<String>),
    Authority {
        scope: String,
        revision: Option<i64>,
    },
}

impl Affected {
    async fn by(core: &DaemonCore, op: &str, params: &Value) -> Self {
        let flag = |name: &str| params[name].as_bool().unwrap_or(false);
        let text = |name: &str| params[name].as_str();
        let reports = match op {
            "measure.open_verification" | "measure.refresh" => !flag("publish"),
            "tracker.design" => params["mode"]["mode"] == "report",
            _ => false,
        };
        if reports || flag("dry_run") {
            return Self::Nothing;
        }
        let scope = match op {
            "authority.grant" | "authority.update" | "authority.revoke" => text("repo"),
            "authority.role.set" | "authority.role.clear" => text("scope"),
            "verify" | "refine.apply" | "refine.refresh" => return Self::repos([text("repo")]),
            _ if op.starts_with("tracker.") || op.starts_with("measure.") => {
                return Self::repos([text("repo"), text("destination")]);
            }
            _ => return Self::Nothing,
        };
        let Some(scope) = scope else {
            return Self::Nothing;
        };
        Self::Authority {
            scope: norm_repo(scope).unwrap_or_else(|_| scope.trim().to_ascii_lowercase()),
            revision: core.store.authority_revision().await.ok(),
        }
    }

    fn repos<const N: usize>(named: [Option<&str>; N]) -> Self {
        let repos = named.into_iter().flatten();
        Self::Repos(repos.filter_map(|repo| norm_repo(repo).ok()).collect())
    }

    async fn wake(self, core: &DaemonCore) {
        match self {
            Self::Nothing => {}
            Self::Repos(repos) => wake_registered(core, &repos).await,
            Self::Authority { scope, revision } => {
                if core.store.authority_revision().await.ok() != revision
                    && let Err(error) = wake_visual_qa_in(core, &scope).await
                {
                    warn!(%scope, %error, "could not schedule Visual QA after an authority change");
                }
            }
        }
    }
}

async fn wake_registered(core: &DaemonCore, repos: &[String]) {
    for repo in repos {
        if !matches!(core.store.get_repo(repo).await, Ok(None)) {
            core.wake_watch(repo, WakeCause::FounderCommand);
        }
    }
}

/// Reruns Visual QA for the open pull requests of a repository, or of an organization's
/// registered ones. A grant or role keeps its scope for life, so this covers its old one too.
async fn wake_visual_qa_in(core: &DaemonCore, scope: &str) -> ForemandResult<()> {
    if core.tracker_write().is_none() || core.config.visual_qa.is_disabled() {
        return Ok(());
    }
    let wake = Wake {
        at: core.clock.now_unix(),
        cause: WakeCause::AuthorityChanged,
    };
    for RepoRecord { repo, .. } in core.store.list_repos().await? {
        let covered = repo == scope || repo.split('/').next() == Some(scope);
        if !covered {
            continue;
        }
        for pull in core.store.list_pulls(&repo, Some("open")).await? {
            let key = WakeKey::VisualQaPass {
                repo: repo.clone(),
                pr: pull.number,
            };
            core.wakes.raise(&key, wake);
        }
    }
    Ok(())
}

async fn dispatch_unary(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let affected = Affected::by(core, op, &params).await;
    let result = dispatch_command(core, lifecycle, op, params).await;
    affected.wake(core).await;
    result
}

async fn dispatch_command(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match op {
        "ping" => {
            parse_empty_params(params, "ping")?;
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "uptime_secs": core.uptime_secs(),
            }))
        }
        "repo.register" => {
            let saved = core
                .register_repo(parse::<RegisterRepoParams>(params)?)
                .await
                .map_err(map_err)?;
            Ok(json!({ "repo": saved }))
        }
        "bootstrap" => handle_bootstrap(core, parse(params)?)
            .await
            .map_err(map_err),
        "bootstrap.startup" => {
            let p = parse(params).map_err(|error| startup_error("bootstrap", error))?;
            handle_bootstrap_startup(core, lifecycle, p).await
        }
        "status" => handle_status(core, lifecycle, parse(params)?)
            .await
            .map_err(map_err),
        "plan" => handle_plan(core, parse(params)?).await.map_err(map_err),
        "reconcile" => handle_reconcile(core, lifecycle, parse(params)?)
            .await
            .map_err(map_err),
        "notify" => {
            let res = core.emit_notice(parse(params)?).await.map_err(map_err)?;
            to_rpc_json(res).map_err(map_err)
        }
        "launch" => {
            let lc = require_lifecycle(lifecycle, op)?;
            let res = lc
                .launch_batch(parse::<LaunchParams>(params)?)
                .await
                .map_err(map_err)?;
            to_rpc_json(res).map_err(map_err)
        }
        "lane.park_armed" => {
            let lc = require_lifecycle(lifecycle, op)?;
            let p: ParkArmedParams = parse(params)?;
            let sel = resolve_lane_selector(p.attempt_id, p.repo, p.issue)?;
            let res = lc
                .park_lane_armed(&sel, p.pr_number)
                .await
                .map_err(map_err)?;
            to_rpc_json(res).map_err(map_err)
        }
        "resume" => handle_resume(require_lifecycle(lifecycle, op)?, parse(params)?).await,
        "stop" => handle_stop(core, require_lifecycle(lifecycle, op)?, parse(params)?).await,
        "verify" => {
            let lc = require_lifecycle(lifecycle, op)?;
            let p: VerifyParams = parse(params)?;
            let res = lc.verify_repo(&p.repo, p.dry_run).await.map_err(map_err)?;
            to_rpc_json(res).map_err(map_err)
        }
        _ => dispatch_by_namespace(core, lifecycle, op, params).await,
    }
}

async fn dispatch_by_namespace(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let namespace = op.split_once('.').map_or(op, |(namespace, _)| namespace);
    let response = match namespace {
        "lint" | "authority" | "alert" | "founder_notice" | "founder_approval" | "capacity"
        | "finding" | "notice" => dispatch_admin_unary(core, op, params).await,
        "observability" => return dispatch_observability(core, op, params).await,
        "slot" => return handle_slot_unary(core, op, params, None).await,
        "quota" | "route" => return handle_governor_unary(core, op, params).await,
        "launch" => return handle_launch_queue(lifecycle, op, params).await,
        "pr" => return handle_pr(core, op, params).await,
        "tracker" => dispatch_tracker_unary(core, lifecycle, op, params).await,
        "refine" => dispatch_refine(core, op, params).await,
        "check" => Box::pin(dispatch_check_unary(core, op, params)).await,
        "measure" => Box::pin(dispatch_measure_unary(core, op, params)).await,
        "repo" | "activity" | "handover" | "recovery_prompt" | "project" => {
            dispatch_parity_unary(core, op, params).await
        }
        _ => None,
    };
    response.unwrap_or_else(|| Err(unknown_op(op)))
}

async fn dispatch_refine(
    core: &Arc<DaemonCore>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    let repo = params["repo"].as_str().map(str::to_owned);
    let goal = params.get("goal").filter(|goal| !goal.is_null()).cloned();
    let issue = params["issue"].as_u64();
    let in_progress = params["in_progress"].as_array().cloned();
    let hypothetical = !params["today"].is_null();
    let response = dispatch_refine_unary(core, op, params).await;
    if hypothetical {
        return response;
    }
    if let (Some(Ok(result)), Some(repo)) = (&response, repo)
        && let Ok(goal) = parse_goal_param(goal.as_ref())
        && let Some(progress) = refinement_progress(op, issue, in_progress, result)
    {
        core.observe_refinement(&repo, goal.as_ref(), progress);
    }
    response
}

fn refinement_progress(
    op: &str,
    issue: Option<u64>,
    in_progress: Option<Vec<Value>>,
    result: &Value,
) -> Option<RefinementProgress> {
    match (op, result["action"].as_str()) {
        ("refine.next", _) => Some(RefinementProgress::Listed(
            (in_progress.iter().flatten())
                .filter_map(Value::as_u64)
                .collect(),
        )),
        ("refine.brief", Some("brief")) => issue.map(RefinementProgress::Drafting),
        (
            "refine.apply" | "refine.refresh",
            Some("applied" | "refreshed" | "design-declared" | "current"),
        ) if result["dry_run"] == false => issue.map(RefinementProgress::Settled),
        _ => None,
    }
}

async fn handle_launch_queue(
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match op {
        "launch.queue" => {
            let lc = require_lifecycle(lifecycle, op)?;
            let result = lc
                .queued_launches
                .enqueue(lc, parse::<LaunchQueueParams>(params)?)
                .await
                .map_err(map_err)?;
            to_rpc_json(result).map_err(map_err)
        }
        "launch.queue_cancel" => {
            let lc = require_lifecycle(lifecycle, op)?;
            let result = lc
                .queued_launches
                .cancel(parse::<LaunchQueueCancelParams>(params)?)
                .await
                .map_err(map_err)?;
            to_rpc_json(result).map_err(map_err)
        }
        _ => Err(unknown_op(op)),
    }
}

async fn handle_plan(core: &DaemonCore, p: RepoScopeParams) -> ForemandResult<Value> {
    let goal = parse_goal_param(p.goal.as_ref())?;
    let excluded_labels = core.effective_exclude_labels(&p.repo, goal.as_ref());
    let c = core
        .plan_repo(&p.repo, goal.as_ref(), p.today.as_deref())
        .await?;
    let mut response = json!({
        "repo": c.plan.repo,
        "plan": c.plan,
        "has_invalid": c.has_invalid,
        "pr_attention": c.pr_attention,
    });
    if !excluded_labels.is_empty() {
        response["excluded_labels"] = json!(excluded_labels);
    }
    Ok(response)
}

async fn handle_reconcile(
    core: &DaemonCore,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    p: ReconcileParams,
) -> ForemandResult<Value> {
    let goal = parse_goal_param(p.goal.as_ref())?;
    let res = if let Some(lc) = lifecycle {
        core.reconcile_with_tracker(&p.repo, goal.as_ref(), || lc.tracked_attempt_ids())
            .await?
    } else {
        core.reconcile(&p.repo, goal.as_ref()).await?
    };
    to_rpc_json(res)
}

async fn handle_resume(lifecycle: &Arc<LaneLifecycle>, p: ResumeParams) -> Result<Value, RpcError> {
    let selector = resolve_lane_selector(p.attempt_id, p.repo, p.issue)?;
    let goal = parse_goal_param(p.goal.as_ref()).map_err(map_err)?;
    let res = lifecycle
        .resume_lane(ResumeLaneRequest {
            selector,
            reason: p.reason,
            command: p.command,
            args: p.args,
            env: p.env,
            dry_run: p.dry_run,
            goal,
            resume_note: p.resume_note,
        })
        .await
        .map_err(map_err)?;
    to_rpc_json(res).map_err(map_err)
}

async fn handle_stop(
    core: &DaemonCore,
    lifecycle: &LaneLifecycle,
    p: StopParams,
) -> Result<Value, RpcError> {
    let sel = resolve_lane_selector(p.attempt_id, p.repo, p.issue)?;
    if let Some(ms) = p.grace_ms
        && ms > MAX_STOP_GRACE_MS
    {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            format!("grace_ms must be <= {MAX_STOP_GRACE_MS}"),
        ));
    }
    let grace = p
        .grace_ms
        .map(Duration::from_millis)
        .unwrap_or(core.config.default_stop_grace);
    let act = match p.action {
        Some(WireStopAction::Term) => StopAction::Term,
        Some(WireStopAction::Kill) => StopAction::Kill,
        Some(WireStopAction::TermThenKill) | None => StopAction::TermThenKill { grace },
    };
    let res = lifecycle
        .stop_lane(&sel, act, p.dry_run)
        .await
        .map_err(map_err)?;
    to_rpc_json(res).map_err(map_err)
}

#[derive(Serialize)]
struct RepoSummary<'a> {
    repo: &'a str,
    checkout_path: Option<&'a str>,
    default_branch: &'a str,
    default_sha: Option<&'a str>,
    config_sha: Option<&'a str>,
    last_sync_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    main_health: Option<MainHealth>,
}

impl<'a> From<&'a RepoRecord> for RepoSummary<'a> {
    fn from(record: &'a RepoRecord) -> Self {
        Self {
            repo: &record.repo,
            checkout_path: record.checkout_path.as_deref(),
            default_branch: &record.default_branch,
            default_sha: record.default_sha.as_deref(),
            config_sha: record.config_sha.as_deref(),
            last_sync_at: record.last_sync_at,
            main_health: None,
        }
    }
}

fn stored_main_health(
    record: &RepoRecord,
    commits: Vec<StoredMainHealthCommit>,
) -> Option<MainHealth> {
    let config = parse_config(record.config_yaml.as_deref()?).ok()?;
    let commits = watch_commits(main_commits_from_stored(commits));
    let policy = health_policy(&config, None);
    Some(main_health(&record.repo, &commits, &policy))
}

struct BootstrapData {
    repo: RepoRecord,
    state: LoadedRepoState,
    goal: Option<GoalInput>,
    excluded_labels: Vec<String>,
    computed: ComputedRepoPlan,
    notices: Vec<NoticeRecord>,
    rate_limits: Vec<RateLimitRecord>,
    scoped_descendants: BTreeSet<u64>,
    event_cursor: i64,
}

async fn load_bootstrap(core: &DaemonCore, p: RepoScopeParams) -> ForemandResult<BootstrapData> {
    let slug = RepoSlug::parse(&p.repo)?.canonical();
    let goal = parse_goal_param(p.goal.as_ref());
    let under = goal
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(|g| positive_under_roots(&g.goal.select))
        .unwrap_or_default();
    let RepoSnapshot {
        repo: repo_rec,
        plan,
        pr_timestamps,
        open_notices: notices,
        rate_limits,
        scoped_descendants,
        event_cursor,
    } = core
        .store
        .load_repo_snapshot_tx(slug.as_str(), under)
        .await?;
    let goal = goal?;
    let pr_timestamps = core
        .store
        .observe_open_pulls_from_snapshot(
            &repo_rec.repo,
            &plan.pulls,
            pr_timestamps,
            core.clock.now_unix(),
        )
        .await?;
    let state = core.prepare_repo_state(&repo_rec, plan, pr_timestamps);
    let excluded_labels = core.effective_exclude_labels(&repo_rec.repo, goal.as_ref());
    let exclude_issues = core.excluded_issue_numbers(&repo_rec.repo, &state.issues, goal.as_ref());
    let mut computed = state.plan(
        &repo_rec,
        goal.as_ref(),
        Some(&exclude_issues),
        p.today.as_deref(),
    )?;
    computed.plan.excluded_labels = excluded_labels.clone();
    core.silence_handed_back(&repo_rec, &state.pulls, &mut computed.pr_attention)
        .await?;
    if p.today.is_none() {
        core.record_admission(
            AdmissionTrigger::Bootstrap,
            goal.as_ref(),
            &computed.plan,
            &state,
        )
        .await;
    }
    Ok(BootstrapData {
        repo: repo_rec,
        state,
        goal,
        excluded_labels,
        computed,
        notices,
        rate_limits,
        scoped_descendants,
        event_cursor,
    })
}

impl BootstrapData {
    async fn bootstrap_payload(self, core: &DaemonCore, startup: bool) -> ForemandResult<Value> {
        let mut lanes = self.state.lanes;
        lanes.retain(|lane| is_active_lane_state(lane.state));
        lanes.sort_unstable_by(|a, b| {
            (&a.started_at, &a.attempt_id).cmp(&(&b.started_at, &b.attempt_id))
        });
        let open_pulls = self
            .state
            .pulls
            .iter()
            .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
            .count();
        let (mut sidecars, broker_ping) = tokio::join!(
            core.probe_sidecars(),
            tokio::time::timeout(Duration::from_millis(250), core.broker.ping()),
        );
        let broker_health = match broker_ping {
            Ok(Ok(_)) if startup => json!("available"),
            Ok(Ok(info)) => json!({ "available": true, "info": info }),
            Ok(Err(e)) => {
                json!({ "available": false, "retryable": e.is_retryable(), "error": e.to_rpc_error().code })
            }
            Err(_) => json!({ "available": false, "retryable": true, "error": "timeout" }),
        };
        let mut payload = json!({
            "repo": RepoSummary::from(&self.repo),
            "status": {
                "default_branch": self.repo.default_branch,
                "default_sha": self.repo.default_sha,
                "open_pulls": open_pulls,
                "active_lanes": lanes.len(),
                "open_notices": self.notices.len(),
                "uptime_secs": core.uptime_secs(),
                "webhook_stats": core.webhook_stats.snapshot(),
            },
            "plan": self.computed.plan,
            "has_invalid": self.computed.has_invalid,
            "pr_attention": self.computed.pr_attention,
            "lanes": lanes,
            "notices": self.notices,
            "rate_limits": self.rate_limits,
            "event_cursor": self.event_cursor,
            "scoped_descendants": self.scoped_descendants,
        });
        if !self.excluded_labels.is_empty() {
            payload["excluded_labels"] = json!(self.excluded_labels);
        }
        if startup {
            sidecars.retain(|probe| probe.state != SidecarHealthState::Reachable);
            for section in ["scope", "goal"] {
                if let Some(fields) = payload["plan"]
                    .get_mut(section)
                    .and_then(Value::as_object_mut)
                {
                    fields.remove("goal");
                }
            }
        }
        payload["sidecars"] = if startup && sidecars.is_empty() {
            json!("reachable")
        } else {
            to_rpc_json(sidecars)?
        };
        payload["broker"] = broker_health;
        Ok(payload)
    }
}

async fn handle_bootstrap(core: &DaemonCore, p: RepoScopeParams) -> ForemandResult<Value> {
    load_bootstrap(core, p)
        .await?
        .bootstrap_payload(core, false)
        .await
}

async fn handle_bootstrap_startup(
    core: &DaemonCore,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    p: RepoScopeParams,
) -> Result<Value, RpcError> {
    let data = load_bootstrap(core, p)
        .await
        .map_err(|error| startup_error("bootstrap", map_err(error)))?;
    let repo = &data.repo.repo;
    let authority = handle_authority_show(
        core,
        AuthorityShowParams {
            repo: Some(repo.clone()),
            include_inactive: false,
        },
    )
    .await
    .map_err(|error| startup_error("authority.show", map_err(error)))?;
    let subjects = data
        .computed
        .plan
        .scope
        .as_ref()
        .map(|scope| scope.targets.clone())
        .unwrap_or_default();
    let readiness = handle_authority_readiness(
        core,
        AuthorityReadinessParams {
            repo: repo.clone(),
            profile: AuthorityReadinessProfile::Routine,
            subjects,
        },
    )
    .await
    .map_err(|error| startup_error("authority.readiness", map_err(error)))?;
    let excluded =
        core.excluded_issue_numbers(&data.repo.repo, &data.state.issues, data.goal.as_ref());
    let rows = data
        .state
        .reconcile_rows(
            &data.repo,
            data.goal.as_ref(),
            &data.scoped_descendants,
            excluded,
        )
        .map_err(|error| startup_error("reconcile", map_err(error)))?;
    let tracked = if let Some(lifecycle) = lifecycle {
        lifecycle.tracked_attempt_ids().await
    } else {
        Default::default()
    };
    let mut actions = to_rpc_json(rows.result(repo, &data.notices, &tracked).actions)
        .map_err(|error| startup_error("reconcile", map_err(error)))?;
    if let Some(entries) = actions.as_array_mut() {
        for action in entries {
            if action["action"] == "review_notice"
                && let Some(fields) = action.as_object_mut()
            {
                fields.remove("message");
            }
        }
    }

    let mut payload = data
        .bootstrap_payload(core, true)
        .await
        .map_err(|error| startup_error("bootstrap", map_err(error)))?;
    payload["authority"] = json!({
        "revision": authority.revision,
        "roles": authority.roles,
        "grants": authority.grants,
    });
    payload["readiness"] = startup_readiness(readiness);
    payload["actions"] = actions;
    Ok(payload)
}

#[derive(Serialize)]
struct UncoveredAuthority {
    action: AuthorityAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<u64>,
    reasons: Vec<AuthorityRefusalEntry>,
}

fn startup_readiness(readiness: AuthorityReadinessResult) -> Value {
    let mut covering_grants = BTreeSet::new();
    let mut uncovered = Vec::new();
    for row in readiness.coverage {
        match row.decision {
            AuthorityDecisionKind::Allow => covering_grants.extend(row.grant_id),
            AuthorityDecisionKind::Refuse => uncovered.push(UncoveredAuthority {
                action: row.action,
                subject: row.subject,
                reasons: row.reasons,
            }),
        }
    }
    json!({
        "profile": readiness.profile,
        "policy_revision": readiness.policy_revision,
        "ready": readiness.ready,
        "covering_grants": covering_grants,
        "uncovered": uncovered,
    })
}

fn startup_error(part: &str, mut error: RpcError) -> RpcError {
    error.message = format!("{part}: {}", error.message);
    error
}

fn status_lanes(
    lanes: &[LaneRecord],
    occupancies: &HashMap<String, (Uuid, LiveOccupancy)>,
) -> Vec<Value> {
    lanes
        .iter()
        .map(|lane| {
            let mut entry = json!(lane);
            let recorded = lane.capability_id.as_deref().map(Uuid::parse_str);
            if lane.state == LaneState::Running
                && let Some((live, occupancy)) = occupancies.get(&lane.attempt_id)
                && recorded == Some(Ok(*live))
            {
                entry["live_occupancy"] = json!(occupancy);
            }
            entry
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrStatusParams {
    repo: String,
    pr: u64,
}

async fn handle_pr(core: &DaemonCore, op: &str, params: Value) -> Result<Value, RpcError> {
    if op != "pr.status" {
        return Err(unknown_op(op));
    }
    let p: PrStatusParams = parse(params)?;
    let repo = norm_repo(&p.repo).map_err(map_err)?;
    let snapshot = core
        .store
        .load_pull_status_snapshot_tx(&repo, p.pr, None)
        .await
        .map_err(|err| map_err(err.into()))?;
    pr_status_json(&repo, p.pr, snapshot, core.reviewer_app_id()).map_err(map_err)
}

pub(super) fn pr_status_json(
    repo: &str,
    pr: u64,
    snapshot: PullStatusSnapshot,
    reviewer_app_id: Option<u64>,
) -> ForemandResult<Value> {
    let required = decode_required_checks(&snapshot.repo)?;
    let Some(pull) = snapshot.pull else {
        return Ok(json!({
            "found": false,
            "repo": repo,
            "pr": pr,
            "event_cursor": snapshot.event_cursor,
        }));
    };
    let mut status = json!({
        "found": true,
        "repo": repo,
        "pr": pr,
        "state": pull.state.to_ascii_lowercase(),
        "head_sha": pull.head_sha,
        "gates": pull_verification_gates(&pull, &required, reviewer_app_id)?,
        "event_cursor": snapshot.event_cursor,
    });
    if let Some(merge_sha) = snapshot.merge_sha {
        status["merge_sha"] = json!(merge_sha);
    }
    Ok(status)
}

async fn handle_status(
    core: &DaemonCore,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    p: StatusParams,
) -> ForemandResult<Value> {
    const RECENT_LAUNCH_FAILURES_WINDOW_SECS: i64 = 24 * 60 * 60;

    let filter = p
        .repo
        .as_deref()
        .map(|raw| Ok::<_, ForemandError>(RepoSlug::parse(raw)?.canonical().as_str().to_owned()))
        .transpose()?;
    let StatusSnapshot {
        repos,
        mut active_lanes,
        open_notices,
        event_cursor,
        mut main_health_commits,
    } = core.store.load_status_snapshot(filter.as_deref()).await?;
    let repos: Vec<_> = repos
        .iter()
        .map(|record| RepoSummary {
            main_health: main_health_commits
                .remove(&record.repo)
                .and_then(|commits| stored_main_health(record, commits)),
            ..RepoSummary::from(record)
        })
        .collect();
    let governor = core.governor.status_view_with_lanes(&active_lanes).await?;
    let now = core.clock.now_unix();
    let recent_launch_failures = core
        .store
        .recent_launch_failures(
            filter.as_deref(),
            now.saturating_sub(RECENT_LAUNCH_FAILURES_WINDOW_SECS),
            now,
        )
        .await?;
    if let Some(repo) = filter.as_deref() {
        active_lanes.retain(|lane| lane.repo == repo);
    }
    let sidecars = core.probe_sidecars().await;
    let occupancies = match lifecycle {
        Some(lifecycle) => lifecycle.live_occupancies().await,
        None => HashMap::new(),
    };
    let mut status = json!({
        "repos": repos,
        "lanes": status_lanes(&active_lanes, &occupancies),
        "open_notices": open_notices,
        "sidecars": sidecars,
        "governor": governor,
        "recent_launch_failures": recent_launch_failures,
        "event_cursor": event_cursor,
        "webhook_stats": core.webhook_stats.snapshot(),
        "uptime_secs": core.uptime_secs(),
        "seatbelt_write_fence": core.config.seatbelt_write_fence,
        "mirrors_dir": core.config.mirrors_root,
        "bases_dir": core.config.bases_root,
        "workspaces_dir": core.config.workspaces_root,
        "trash_dir": core.config.trash_root,
        "lane_users": core.config.lane_identity.restricted_users(),
        "lane_path": core.config.default_lane_env.get("PATH"),
        "harness_commands": core.config.harness_commands,
        "lane_socket_path": core.config.lane_socket_path,
        "webhook_bind_addr": core.config.webhook.bind_addr.to_string(),
        "webhook_configured": core.config.webhook.secret.is_some(),
        "github_sync_configured": core.github_sync_configured(),
    });
    if let Some(dir) = &core.config.caches_root {
        status["caches_dir"] = json!(dir);
    }
    if core.config.disable_auto_merge {
        let relay = core.require_relay_policy().await;
        status["disable_auto_merge"] = json!(true);
        status["relay_policy_error"] = json!(relay.err().map(|error| error.to_string()));
    }
    if core.config.visual_qa.is_disabled() {
        status["disable_visual_qa"] = json!(true);
        status["visual_qa_required_by"] = json!(core.repos_requiring_visual_qa().await?);
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use foreman_contract::schema::validate_command_result;
    use foreman_protocol::PressureLevel;
    use foreman_runtime::StaticPressureProbe;
    use foreman_store::StoredCommitCheck;
    use foreman_store::test_support::{TempStore, make_pull, make_repo, starting_lane};
    use foreman_test_support::{FixedClock, MockUnixRpcServer};

    use super::*;
    use crate::config::VisualQaMode;
    use crate::{DaemonConfig, InMemoryBrokerClient, SidecarEndpoints};

    #[test]
    fn status_gives_occupancy_only_to_the_running_row_of_the_live_generation() {
        let (attempt, live, earlier) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let occupancy = LiveOccupancy {
            compaction_count: Some(1),
            ..LiveOccupancy::default()
        };
        let occupancies = HashMap::from([(attempt.to_string(), (live, occupancy))]);
        for (state, id, capability, shown) in [
            (LaneState::Running, attempt, Some(live), true),
            (LaneState::Running, attempt, Some(earlier), false),
            (LaneState::Running, attempt, None, false),
            (LaneState::Running, Uuid::new_v4(), Some(live), false),
            (LaneState::ParkedArmed, attempt, Some(live), false),
            (LaneState::ParkedArmed, attempt, Some(earlier), false),
            (LaneState::Resuming, attempt, Some(live), false),
            (LaneState::Starting, attempt, Some(live), false),
        ] {
            let lane = LaneRecord {
                state,
                capability_id: capability.map(|id| id.to_string()),
                ..starting_lane(&id.to_string(), "acme/app", 1, 1)
            };
            let mut expected = json!(lane);
            if shown {
                expected["live_occupancy"] = json!({"compaction_count": 1});
            }
            assert_eq!(status_lanes(&[lane], &occupancies), [expected], "{state:?}");
        }
    }

    #[tokio::test]
    async fn founder_status_reports_caches_dir_only_when_configured() {
        let store = TempStore::open().unwrap();
        let root = store.path().parent().unwrap();
        let mut cfg = DaemonConfig::in_dir(root);
        cfg.lane_socket_path = Some(root.join("foremand-lane.sock"));
        let sidecars = SidecarEndpoints {
            broker: root.join("broker.sock"),
            relay: root.join("relay.sock"),
            reviewer: root.join("reviewer.sock"),
            qa_lane: root.join("qa-lane.sock"),
            qa_founder: root.join("qa-founder.sock"),
            diag: root.join("diag.sock"),
        };
        let clock = FixedClock::arc(1_700_000_000);
        let broker = Arc::new(InMemoryBrokerClient::with_clock(clock.clone()));
        for caches_root in [Some(root.join("caches")), None] {
            let expected = caches_root.as_ref().map(|dir| json!(dir));
            cfg.caches_root = caches_root;
            let core = DaemonCore::new(
                cfg.clone(),
                store.store().clone(),
                broker.clone(),
                clock.clone(),
                sidecars.clone(),
            )
            .unwrap()
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Normal,
            )));
            let status = handle_status(&core, None, StatusParams::default())
                .await
                .unwrap();
            assert_eq!(status.get("caches_dir"), expected.as_ref());
            validate_command_result("v2-status", &status).unwrap();
        }
    }

    #[tokio::test]
    async fn status_reports_main_health_only_with_a_readable_config_and_stored_commits() {
        const CONFIG: &str = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n";
        let store = TempStore::open().unwrap();
        let root = store.path().parent().unwrap();
        let mut cfg = DaemonConfig::in_dir(root);
        cfg.lane_socket_path = Some(root.join("foremand-lane.sock"));
        let core = DaemonCore::new(
            cfg,
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::new()),
            FixedClock::arc(1_700_000_000),
            SidecarEndpoints::in_dir(root),
        )
        .unwrap();
        for (repo, config, has_commits, expected) in [
            ("acme/failing", Some(CONFIG), true, Some("failed")),
            ("acme/no-commits", Some(CONFIG), false, None),
            ("acme/no-config", None, true, None),
            ("acme/unreadable", Some("contract: ["), true, None),
        ] {
            let mut record = make_repo(repo);
            record.config_yaml = config.map(str::to_owned);
            core.store.upsert_repo(record).await.unwrap();
            if has_commits {
                let failed = StoredMainHealthCommit {
                    oid: "a".repeat(40),
                    checks: vec![StoredCommitCheck {
                        name: "CI".into(),
                        state: "FAILURE".into(),
                        ..StoredCommitCheck::default()
                    }],
                };
                let stored = core.store.replace_main_health_commits(repo, vec![failed]);
                stored.await.unwrap();
            }
            let params = StatusParams {
                repo: Some(repo.into()),
            };
            let status = handle_status(&core, None, params).await.unwrap();
            validate_command_result("v2-status", &status).unwrap();
            let health = status["repos"][0].get("main_health");
            let completed = health.map(|health| health["last_completed"]["status"].clone());
            assert_eq!(completed, expected.map(Value::from), "{repo}");
        }
    }

    #[test]
    fn status_reports_a_restricted_host_within_its_schema() {
        const CONFIG: &str = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Visual QA]\n";
        let policy = MockUnixRpcServer::start("policy.sock", |_, _| {
            Ok(json!({"status": "ok", "policy_version": 1, "pr_only": true}))
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = TempStore::open().unwrap();
            let root = store.path().parent().unwrap();
            let mut repo = make_repo("acme/app");
            repo.config_yaml = Some(CONFIG.into());
            store.store().upsert_repo(repo).await.unwrap();
            for (restricted, relay, confirmed) in [
                (true, policy.socket_path.clone(), true),
                (true, root.join("absent.sock"), false),
                (false, root.join("absent.sock"), false),
            ] {
                let mut cfg = DaemonConfig::in_dir(root);
                cfg.lane_socket_path = Some(root.join("foremand-lane.sock"));
                cfg.disable_auto_merge = restricted;
                cfg.visual_qa = VisualQaMode::from(restricted);
                let core = DaemonCore::new(
                    cfg,
                    store.store().clone(),
                    Arc::new(InMemoryBrokerClient::new()),
                    FixedClock::arc(1_700_000_000),
                    SidecarEndpoints {
                        relay,
                        ..SidecarEndpoints::in_dir(root)
                    },
                )
                .unwrap();
                let mut status = handle_status(&core, None, StatusParams::default())
                    .await
                    .unwrap();
                validate_command_result("v2-status", &status).unwrap();
                let expected = restricted.then_some(json!(true));
                assert_eq!(status.get("disable_auto_merge"), expected.as_ref());
                assert_eq!(status.get("disable_visual_qa"), expected.as_ref());
                let required_by = restricted.then(|| json!(["acme/app"]));
                assert_eq!(status.get("visual_qa_required_by"), required_by.as_ref());
                let error = status.get("relay_policy_error");
                assert_eq!(error.is_some(), restricted);
                assert_eq!(error.is_some_and(Value::is_null), confirmed);
                status["unknown"] = json!(true);
                assert!(validate_command_result("v2-status", &status).is_err());
            }
        });
    }

    #[tokio::test]
    async fn authority_show_matches_its_schema_with_and_without_a_repo() {
        let store = TempStore::open().unwrap();
        let root = store.path().parent().unwrap();
        let core = DaemonCore::new(
            DaemonConfig::in_dir(root),
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::new()),
            FixedClock::arc(1_700_000_000),
            SidecarEndpoints::in_dir(root),
        );
        let core = Arc::new(core.unwrap());
        core.store.upsert_repo(make_repo("acme/app")).await.unwrap();
        let role = json!({"scope": "acme", "role": "autonomous", "retry_cap": 3});
        let grant = json!({
            "repo": "acme/app", "id": "g1", "allow": ["retry-extension"], "expires": "2023-11-20",
            "subjects": [7], "retry_allowance": 1,
        });
        for (op, params) in [("authority.role.set", role), ("authority.grant", grant)] {
            dispatch_unary(&core, None, op, params).await.unwrap();
        }
        for params in [json!({}), json!({"repo": "acme/app"})] {
            let repo = params.get("repo").cloned();
            let mut shown = dispatch_unary(&core, None, "authority.show", params)
                .await
                .unwrap();
            validate_command_result("v2-authority-show", &shown).unwrap();
            assert_eq!(shown.get("repo"), repo.as_ref());
            for list in ["roles", "grants"] {
                assert_eq!(shown[list].as_array().map(Vec::len), Some(1), "{list}");
                let mut extra = shown.clone();
                extra[list][0]["unknown"] = json!(true);
                assert!(validate_command_result("v2-authority-show", &extra).is_err());
            }
            shown["unknown"] = json!(true);
            assert!(validate_command_result("v2-authority-show", &shown).is_err());
        }
    }

    #[tokio::test]
    async fn founder_commands_raise_no_wake_that_could_only_fail() {
        let store = TempStore::open().unwrap();
        let core = DaemonCore::new(
            DaemonConfig::in_dir(store.path().parent().unwrap()),
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::new()),
            FixedClock::arc(1_700_000_000),
            SidecarEndpoints::in_dir(store.path().parent().unwrap()),
        );
        let core = Arc::new(core.unwrap());
        assert!(core.tracker_write().is_none());
        core.store.upsert_repo(make_repo("acme/app")).await.unwrap();
        let pull = make_pull("acme/app", 7, &"b".repeat(40), &"a".repeat(40));
        core.store.upsert_pull(pull).await.unwrap();

        let role = json!({"scope": "acme", "role": "autonomous"});
        let set = dispatch_unary(&core, None, "authority.role.set", role).await;
        assert_eq!(set.unwrap()["status"], "role_set");
        let intake = json!({
            "repo": "acme/app", "subject": 1, "destination": "acme/unregistered", "key": "api",
            "action": "organization-issue-intake", "target": {"mode": "existing", "existing": 2},
        });
        let refused = dispatch_unary(&core, None, "tracker.issue_intake", intake).await;
        assert!(refused.is_err(), "{refused:?}");

        let schedule = core.wakes.schedule();
        let raised: Vec<_> = schedule.waiting().map(|(key, _)| key.to_string()).collect();
        assert_eq!(raised, ["watch:acme/app"]);
    }

    #[test]
    fn repo_summary_preserves_metadata_without_config_or_sync_internals() {
        let record = RepoRecord {
            repo: "acme/app".into(),
            checkout_path: Some("/tmp/app".into()),
            default_branch: "trunk".into(),
            default_sha: Some("abc1234".into()),
            config_yaml: Some("contract: 2".into()),
            config_sha: Some("def5678".into()),
            release_source_json: Some("{}".into()),
            etag_issues: Some("issues".into()),
            etag_pulls: Some("pulls".into()),
            last_sync_at: Some(123),
        };
        assert_eq!(
            json!(RepoSummary::from(&record)),
            json!({
                "repo": "acme/app",
                "checkout_path": "/tmp/app",
                "default_branch": "trunk",
                "default_sha": "abc1234",
                "config_sha": "def5678",
                "last_sync_at": 123,
            })
        );
    }

    #[test]
    fn a_draft_is_in_flight_from_its_brief_until_a_live_write() {
        let drafts = |op: &str, result: Value| {
            let progress = refinement_progress(op, Some(4), Some(vec![json!(7)]), &result);
            progress.map(|progress| match progress {
                RefinementProgress::Listed(issues) => ("listed", Vec::from_iter(issues)),
                RefinementProgress::Drafting(issue) => ("drafting", vec![issue]),
                RefinementProgress::Settled(issue) => ("settled", vec![issue]),
            })
        };
        let write = |action: &str, dry_run: bool| json!({"action": action, "dry_run": dry_run});
        for (op, result, expected) in [
            ("refine.next", json!({}), Some(("listed", vec![7]))),
            (
                "refine.brief",
                json!({"action": "brief"}),
                Some(("drafting", vec![4])),
            ),
            ("refine.brief", json!({"action": "refused"}), None),
            (
                "refine.apply",
                write("applied", false),
                Some(("settled", vec![4])),
            ),
            ("refine.apply", write("applied", true), None),
            ("refine.apply", write("refused", false), None),
            (
                "refine.refresh",
                write("refreshed", false),
                Some(("settled", vec![4])),
            ),
        ] {
            assert_eq!(drafts(op, result.clone()), expected, "{op} {result}");
        }
    }
}
