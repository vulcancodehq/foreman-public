//! Thin, synchronous Foreman CLI library for offline contract linting/planning and
//! `foremand` Unix-socket control plane RPC commands.
//!
//! Remains 100% synchronous (no async runtime) so cold-start latency stays `<5ms` and RSS `<8 MB`.

mod admin;
mod atomic_rename;
mod check;
mod coordinator_label;
mod debug_bundle;
mod doctor;
mod exec;
mod goal_flags;
mod history;
mod lane_gh_wrapper;
use upgrade::lane_pair;
mod local_inspect;
mod logs;
mod new_path;
mod posix;
mod refine_measure;
mod relay_gh;
mod roles;
mod routes;
mod rpc_client;
mod skills;
mod telemetry;
mod tracker;
mod upgrade;

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand};
use foreman_contract::goal::{offline_goal_closure_review, resolve_goal};
use foreman_contract::lint::lint_snapshot;
use foreman_contract::planner::state::{DerivedState, derive_states};
use foreman_contract::planner::{GoalOutcome, Plan, PlanInputs, PlanLoad, plan_with_states};
use foreman_contract::report::{format_lint, format_plan};
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::snapshot::{Snapshot, parse_fixture_snapshot_yaml, parse_snapshot_json};
use foreman_contract::{GoalClosureReview, GoalClosureUnavailableReason};
use foreman_ipc::cli::{
    CliError, JsonView, emit_cli_error, emit_json_or, emit_result, resolve_timeout_ms,
    validate_socket_override, write_stdout_line,
};
use foreman_protocol::observability::{LaneDetailParams, LaneDetailResult};
use foreman_protocol::{
    ERR_OUTSIDE_GOAL, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, EventsSubscribeParams,
    LaneAccount, LaneResumeReason, LaneSelector, LaunchParams, LintParams, LintResult,
    MAX_CONTROL_FRAME_BYTES, MAX_STOP_GRACE_MS, NoticeKind, NotifyParams, ParkArmedParams,
    ReconcileParams, RegisterRepoParams, RepoScopeParams, ResumeParams, StatusParams, StopParams,
    VerifyParams, WireStopAction,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::admin::{
    AlertArgs, AuthorityArgs, CapacityArgs, CapacityClearArgs, FindingArgs, FounderApprovalArgs,
    FounderNoticeArgs, QuotaArgs, RouteExhaustArgs, run_alert, run_authority, run_capacity,
    run_capacity_clear, run_finding, run_founder_approval, run_founder_notice, run_notice_ack,
    run_quota, run_route_exhaust,
};
use crate::debug_bundle::{DEFAULT_MAX_BYTES, MIN_MAX_BYTES, run_debug_bundle};
#[cfg(feature = "test-support")]
pub use crate::doctor::DoctorHostPaths;
use crate::doctor::{DoctorOptions, run_doctor_checks};
use crate::goal_flags::{GoalFlags, ResolvedTarget, TargetState};
use crate::local_inspect::{
    ActivityArgs, CiProfileArgs, ConfigArgs, ContextArgs, HandoverArgs, InitArgs, LanesArgs,
    ProjectSyncArgs, RecoveryPromptArgs, RunDiagnosticArgs, StateArgs, run_activity,
    run_ci_profile, run_config, run_context, run_diagnostic, run_handover, run_init, run_lanes,
    run_project_sync, run_recovery_prompt, run_state,
};
use crate::logs::{Daemon as LogDaemon, MAX_LANE_TAIL, Selector as LogSelector, run_logs};
use crate::refine_measure::{MeasureArgs, RefineArgs, run_measure, run_refine};
use crate::routes::{RoutesArgs, run_routes};
use crate::rpc_client::{
    DEFAULT_RPC_TIMEOUT, RpcClient, RpcClientError, launch_rpc_timeout, resolve_socket_path,
};
use crate::telemetry::{parse_since, run_telemetry};
use crate::tracker::{
    DecideArgs, DesignArgs, DisarmArgs, HoldArgs, IssueIntakeArgs, IssueWriteArgs, PrCloseArgs,
    PrReadyArgs, RearmArgs, RetireArgs, run_decide, run_design, run_disarm, run_hold,
    run_issue_intake, run_issue_write, run_pr_close, run_pr_ready, run_rearm, run_retire,
};
use crate::upgrade::{UpgradeArgs, run_upgrade};

#[derive(Debug, Parser)]
#[command(
    name = "foreman",
    disable_version_flag = true,
    about = "Deterministic Foreman v2 repository contract linter, planner, and control plane CLI"
)]
struct Cli {
    /// Print version information (supports --json).
    #[arg(short = 'v', short_alias = 'V', long = "version")]
    version: bool,

    /// Emit structured JSON output on stdout.
    #[arg(long, global = true)]
    json: bool,

    /// Override `foremand` Unix domain socket path (or set FOREMAN_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Unary RPC read/write timeout in milliseconds (default: 30000).
    #[arg(long, global = true, value_name = "MS")]
    timeout_ms: Option<u64>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Lint a tracked repository via `foremand`, or an offline fixture/JSON snapshot against Contract v2.
    Lint(LintArgs),
    /// Compute a deterministic work plan from an offline fixture/snapshot or via `foremand`.
    Plan(PlanArgs),
    /// Check liveness and metadata of the running `foremand` control plane.
    Ping,
    /// Register or update a tracked repository in `foremand`.
    Register(RegisterArgs),
    /// Single-call warm coordinator bootstrap for a tracked repository via `foremand`.
    Bootstrap(BootstrapArgs),
    /// Launch one or more implementer lanes concurrently via `foremand`.
    Launch(LaunchArgs),
    /// Park an active lane after arming auto-merge and revoke its capability token.
    ParkArmed(ParkArmedArgs),
    /// Stream watch events (replay + live push) from `foremand`.
    Events(EventsArgs),
    /// Show global or single-repository status from `foremand`.
    Status(StatusArgs),
    /// Compute read-only owed reconciliation actions for a repository via `foremand`.
    Reconcile(ReconcileArgs),
    /// Verify merged PRs and reclaim retired/merged workspaces via `foremand`.
    Verify(VerifyArgs),
    /// Stop a lane and revoke its capability token via `foremand`.
    Stop(StopArgs),
    /// Resume a parked or exited lane via `foremand`.
    Resume(ResumeArgs),
    /// Persist and emit an operator/coordinator notice via `foremand`.
    Notify(NotifyArgs),
    /// Acquire a build/resource slot lease, run a command with background heartbeats, and release on exit.
    Exec(ExecArgs),
    /// Run native health, isolation, sidecar socket, pressure, storage, and sandbox diagnostics.
    Doctor(DoctorArgs),
    /// Manage delegated founder authority grants, roles, checks, and readiness.
    Authority(AuthorityArgs),
    /// Record, check, or list deduplicated operator outage alerts.
    Alert(AlertArgs),
    /// Record, list, or acknowledge structured founder notices.
    FounderNotice(FounderNoticeArgs),
    /// Manage founder approval requests and lifecycle transitions.
    FounderApproval(FounderApprovalArgs),
    /// Show resource governor pressure, quotas, and active route exhaustions.
    Capacity(CapacityArgs),
    /// Clear active route exhaustion marks (requires --founder).
    CapacityClear(CapacityClearArgs),
    /// Manage per-repository admission quotas via `foremand`.
    Quota(QuotaArgs),
    /// Report a route exhaustion window to `foremand`.
    RouteExhaust(RouteExhaustArgs),
    /// Record or list non-blocking coordinator findings.
    Finding(FindingArgs),
    /// Create, edit, append decisions/questions, migrate, close, or reclassify GitHub issues.
    IssueWrite(Box<IssueWriteArgs>),
    /// Answer an identified open decision question and manage the `needs: decision` gate.
    Decide(DecideArgs),
    /// Hold an open issue on an open local blocker with a dated coordinator decision.
    Hold(HoldArgs),
    /// Close a pull request under founder or delegated `pr-closure` authority.
    PrClose(PrCloseArgs),
    /// Mark a draft pull request ready for review after Pair review succeeds on head.
    PrReady(PrReadyArgs),
    /// Re-arm GitHub auto-merge on eligible open pull requests.
    Rearm(RearmArgs),
    /// Disarm GitHub auto-merge on approval-gated or late-conflicting pull requests.
    Disarm(DisarmArgs),
    /// Retire a lane cleanly under founder or delegated `recovery-followup` authority.
    Retire(RetireArgs),
    /// Report, file, or adopt a visual design issue for a product issue.
    Design(DesignArgs),
    /// File or link a cross-repository dependency issue under an organization intake grant.
    IssueIntake(IssueIntakeArgs),
    /// Select refinement candidates, build drafting briefs, validate/apply drafts, or refresh bases.
    Refine(Box<RefineArgs>),
    /// Issue/claim/import performance tickets, open post-merge verifications, or refresh PR decisions.
    Measure(MeasureArgs),
    /// Sign, publish and inspect scheduled observation checks.
    Check {
        #[command(subcommand)]
        action: check::CheckAction,
    },
    /// Detect git checkout/origin/branch context and optional skill arguments locally.
    Context(ContextArgs),
    /// Discover installed local and user skills/routes.
    Routes(RoutesArgs),
    /// Render or check the installed Foreman skills locally.
    Skills {
        #[command(subcommand)]
        action: skills::SkillsAction,
    },
    /// Show or set the model and effort of each role in /etc/foreman/roles.json.
    Roles {
        #[command(subcommand)]
        action: roles::RolesAction,
    },
    /// Inspect `.github/workflows/*.yml` triggers, jobs, and check names locally.
    CiProfile(CiProfileArgs),
    /// Run an allowlisted GitHub CLI command using the current lane capability.
    RelayGh(relay_gh::RelayGhArgs),
    #[command(name = lane_gh_wrapper::COMMAND, hide = true)]
    LaneGhWrapper(lane_gh_wrapper::LaneGhWrapperArgs),
    /// Upgrade Foreman native binaries, distribution skills/plugins, and installed services.
    Upgrade(UpgradeArgs),
    /// Derive per-issue workflow state offline from a fixture/snapshot or online via `foremand`.
    State(StateArgs),
    /// Inspect and explain effective `.github/foreman.yml` configuration offline or via `foremand`.
    Config(ConfigArgs),
    /// List active or all implementer lanes for a repository via `foremand`.
    Lanes(LanesArgs),
    /// Show scrubbed lane, review or QA output, or a daemon's log.
    Logs(LogsArgs),
    /// Collect the records of an attempt, issue or pull request in a new local directory.
    DebugBundle(DebugBundleArgs),
    /// Export metadata about lanes, reviews and assessments.
    Telemetry {
        #[command(subcommand)]
        action: TelemetryAction,
    },
    /// Summarize bounded lane and event activity over a time window via `foremand`.
    Activity(ActivityArgs),
    /// Generate a structured coordinator handover summary via `foremand`.
    Handover(HandoverArgs),
    /// Generate a concise post-compaction recovery prompt via `foremand`.
    RecoveryPrompt(RecoveryPromptArgs),
    /// Initialize required contract labels idempotently and register a repository via `foremand`.
    Init(InitArgs),
    /// Synchronize derived issue states to a GitHub ProjectV2 board via `foremand`.
    ProjectSync(ProjectSyncArgs),
    /// Run a bounded diagnostic check on `foreman-diagd` (`diag.sock`).
    RunDiagnostic(RunDiagnosticArgs),
}

#[derive(Debug, Args)]
struct LaneSelectorFlags {
    /// Repository slug (`owner/name`) when selecting by repository and issue.
    #[arg(value_name = "REPO", conflicts_with = "attempt_id")]
    repo: Option<String>,

    /// Issue number when selecting by repository and issue.
    #[arg(value_name = "ISSUE", conflicts_with = "attempt_id")]
    issue: Option<u64>,

    /// Lane attempt UUID (mutually exclusive with `<REPO> <ISSUE>`).
    #[arg(long, value_name = "UUID")]
    attempt_id: Option<String>,
}

#[derive(Debug, Args)]
struct LaneExecFlags {
    #[arg(long, value_name = "PATH")]
    command: Option<PathBuf>,
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
}

struct ResolvedLaneExec {
    command: Option<PathBuf>,
    args: Option<Vec<String>>,
    env: BTreeMap<String, String>,
}

impl LaneExecFlags {
    fn resolve(self) -> Result<ResolvedLaneExec, CliError> {
        let env = parse_env_pairs(&self.env)?;
        let has_cmd_or_args = self.command.is_some() || !self.args.is_empty();
        Ok(ResolvedLaneExec {
            command: self.command,
            args: has_cmd_or_args.then_some(self.args),
            env,
        })
    }
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .args(["fixture", "snapshot", "repo"])
))]
struct LintArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "PATH")]
    fixture: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    snapshot: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .args(["fixture", "snapshot", "repo"])
))]
struct PlanArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "PATH")]
    fixture: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    snapshot: Option<PathBuf>,
    #[command(flatten)]
    goal: GoalFlags,
    #[arg(long, value_name = "NUMBERS")]
    running: Option<String>,
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RegisterArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PATH_OR_URL")]
    checkout_path: Option<String>,
    #[arg(long, value_name = "BRANCH")]
    default_branch: Option<String>,
    #[arg(long, value_name = "SHA")]
    default_sha: Option<String>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    #[arg(long, value_name = "SHA")]
    config_sha: Option<String>,
}

/// A positional issue that stands for `--under` or `--issue`.
#[derive(Debug, Args)]
struct IssueTarget {
    /// Issue `<N>` or `#<N>`: selects an Epic or parent as `--under`, any other issue as `--issue`.
    #[arg(
        value_name = "ISSUE",
        value_parser = parse_issue_selector,
        conflicts_with_all = ["goal_issues", "goal_under", "goal_targets", "goal_file"]
    )]
    target: Option<u64>,
}

fn parse_issue_selector(raw: &str) -> Result<u64, String> {
    let digits = raw.strip_prefix('#').unwrap_or(raw);
    digits
        .parse()
        .ok()
        .filter(|&number| number > 0 && digits.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| "expected a positive issue number, <N> or #<N>".to_owned())
}

#[derive(Debug, Args)]
struct BootstrapArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[command(flatten)]
    target: IssueTarget,
    #[command(flatten)]
    goal: GoalFlags,
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
    /// Return the compact coordinator startup digest.
    #[arg(long)]
    startup: bool,
}

#[derive(Debug, Args)]
struct LaunchArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(required = true, value_name = "ISSUE")]
    issues: Vec<u64>,
    #[arg(long, default_value = "primary", value_name = "ACCOUNT")]
    account: String,
    #[arg(long, value_name = "ROUTE")]
    route: Option<String>,
    #[arg(long, value_name = "SHA")]
    base_sha: Option<String>,
    #[command(flatten)]
    exec: LaneExecFlags,
    #[command(flatten)]
    goal: GoalFlags,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct ParkArmedArgs {
    #[command(flatten)]
    selector: LaneSelectorFlags,
    #[arg(long, value_name = "PR")]
    pr: u64,
}

#[derive(Debug, Args)]
struct EventsArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "SEQ")]
    since: Option<u64>,
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    /// Close after one burst (250 ms) or an idle heartbeat (1800 s).
    #[arg(long)]
    wait_batch: bool,
    /// Close this many milliseconds after first delivery (zero drains replay).
    #[arg(long, value_name = "MS", value_parser = clap::value_parser!(u64).range(EventsSubscribeParams::BATCH_MS))]
    batch_ms: Option<u64>,
    /// Close with no output if idle for this many seconds.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(EventsSubscribeParams::WAIT_SECS))]
    max_wait_secs: Option<u64>,
}

#[derive(Debug, Args)]
struct StatusArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
}

#[derive(Debug, Args)]
struct ReconcileArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[command(flatten)]
    goal: GoalFlags,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("stop_signal").args(["kill", "term", "grace_ms"])))]
struct StopArgs {
    #[command(flatten)]
    selector: LaneSelectorFlags,
    #[arg(long)]
    kill: bool,
    #[arg(long)]
    term: bool,
    #[arg(long, value_name = "MS")]
    grace_ms: Option<u64>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct ResumeArgs {
    #[command(flatten)]
    selector: LaneSelectorFlags,
    #[arg(long, default_value = "manual", value_name = "REASON")]
    reason: String,
    #[command(flatten)]
    exec: LaneExecFlags,
    #[command(flatten)]
    goal: GoalFlags,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct NotifyArgs {
    #[arg(value_name = "REPO", required_unless_present = "ack")]
    repo: Option<String>,
    #[arg(long, value_name = "KIND", required_unless_present = "ack")]
    kind: Option<String>,
    #[arg(long, value_name = "TEXT", required_unless_present = "ack")]
    message: Option<String>,
    #[arg(long, value_name = "ISSUE")]
    issue: Option<u64>,
    #[arg(long, value_name = "PR")]
    pr: Option<u64>,
    #[arg(long, value_name = "NOTICE_ID", conflicts_with_all = ["repo", "kind", "message", "issue", "pr"])]
    ack: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExecArgs {
    /// Resource slot kind to acquire (e.g. `build`).
    #[arg(long, value_name = "KIND")]
    pub(crate) slot: String,
    /// Maximum milliseconds to wait for a free slot before failing.
    #[arg(long, value_name = "MS")]
    pub(crate) wait_timeout_ms: Option<u64>,
    /// Requested lease TTL in seconds (clamped by daemon to 10..=600).
    #[arg(long, value_name = "SECS")]
    pub(crate) lease_ttl_secs: Option<u64>,
    /// Command and arguments to execute while holding the slot (pass after `--`).
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    pub(crate) command: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct LogsArgs {
    #[command(subcommand)]
    pub(crate) source: LogSource,
}

#[derive(Debug, Subcommand)]
pub(crate) enum LogSource {
    /// Show the scrubbed output of a lane generation.
    Lane(LaneLogArgs),
    /// Show the scrubbed output of a design lane generation.
    Design(LaneLogArgs),
    /// Show the transcript of a review or discussion job.
    Review(ReviewLogArgs),
    /// Show the transcript of a Visual QA assessment.
    Qa(QaLogArgs),
    /// Show the log of a Foreman daemon.
    Daemon(DaemonLogArgs),
}

#[derive(Debug, Args)]
pub(crate) struct LaneLogArgs {
    /// Attempt UUID, `issue:<N>` or `pr:<N>` for the newest attempt.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: LogSelector,
    /// Repository of the issue or pull request (default: the current checkout's).
    #[arg(long, value_name = "REPO")]
    pub(crate) repo: Option<String>,
    /// Generation of the attempt (default: the newest).
    #[arg(long = "gen", value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) generation: Option<u32>,
    /// Show only the last N records.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(..=MAX_LANE_TAIL))]
    pub(crate) tail: Option<u32>,
    /// Keep printing new records until the generation ends.
    #[arg(long)]
    pub(crate) follow: bool,
    /// Print the stored, already scrubbed JSONL records unchanged.
    #[arg(long)]
    pub(crate) raw: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ReviewLogArgs {
    /// Job UUID, `issue:<N>` or `pr:<N>` for the newest job.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: LogSelector,
    /// Repository of the issue or pull request (default: the current checkout's).
    #[arg(long, value_name = "REPO")]
    pub(crate) repo: Option<String>,
    /// Select the newest job of this review round.
    #[arg(long, value_name = "N")]
    pub(crate) round: Option<u32>,
    /// Select the newest job of this reviewer.
    #[arg(long, value_name = "ID")]
    pub(crate) reviewer: Option<String>,
    /// Show only the last N records.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=MAX_LANE_TAIL))]
    pub(crate) tail: Option<u32>,
}

#[derive(Debug, Args)]
pub(crate) struct QaLogArgs {
    /// Assessment UUID, `issue:<N>` or `pr:<N>` for the newest assessment.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: LogSelector,
    /// Repository of the issue or pull request (default: the current checkout's).
    #[arg(long, value_name = "REPO")]
    pub(crate) repo: Option<String>,
    /// Select the newest assessment of this scenario, and show only its screens and records.
    #[arg(long, value_name = "ID")]
    pub(crate) scenario: Option<String>,
    /// Show only the last N records.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=MAX_LANE_TAIL))]
    pub(crate) tail: Option<u32>,
}

#[derive(Debug, Args)]
pub(crate) struct DaemonLogArgs {
    #[arg(value_enum, value_name = "DAEMON")]
    pub(crate) daemon: LogDaemon,
    /// Show the last N lines (default: 200).
    #[arg(long, value_name = "N")]
    pub(crate) tail: Option<usize>,
    /// Keep printing new lines until interrupted.
    #[arg(long)]
    pub(crate) follow: bool,
    /// Read the standard error log.
    #[arg(long)]
    pub(crate) err: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DebugBundleArgs {
    /// Attempt UUID, `issue:<N>` or `pr:<N>`.
    #[arg(value_name = "SELECTOR")]
    pub(crate) selector: LogSelector,
    /// Repository of the issue or pull request (default: the current checkout's).
    #[arg(long, value_name = "REPO")]
    pub(crate) repo: Option<String>,
    /// Directory to create. It must not exist.
    #[arg(long, value_name = "DIR")]
    pub(crate) out: PathBuf,
    /// Limit for all files together (default: 64 MiB).
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_MAX_BYTES,
        value_parser = clap::value_parser!(u64).range(MIN_MAX_BYTES..)
    )]
    pub(crate) max_bytes: u64,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TelemetryAction {
    /// Write one JSON object per lane generation, review job and assessment, newest first.
    Export(ExportArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ExportArgs {
    /// Export only the newest N records.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) last: Option<u64>,
    /// Export only this repository.
    #[arg(long, value_name = "REPO")]
    pub(crate) repo: Option<String>,
    /// Export only records from this ISO 8601 time or UTC date on.
    #[arg(long, value_name = "TIME", value_parser = parse_since)]
    pub(crate) since: Option<i64>,
    /// Replace repository names with stable pseudonyms.
    #[arg(long)]
    pub(crate) scrub_repo_names: bool,
    /// Write to this new file instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Treat any `warn` check as a finding (exit 1).
    #[arg(long)]
    strict: bool,
    /// Override runtime socket directory for security sidecar daemons (default: /var/run/foreman).
    #[arg(long, value_name = "PATH")]
    run_dir: Option<PathBuf>,
    /// Skip Tailscale Funnel webhook checks.
    #[arg(long)]
    skip_tailscale: bool,
    /// Skip the macOS Seatbelt launcher and profile check.
    #[arg(long)]
    skip_seatbelt: bool,
}

fn dry_label(dry: bool, verb: &str) -> String {
    if dry {
        format!("dry-run {verb}")
    } else {
        verb.to_owned()
    }
}

fn selector_from_flags(flags: LaneSelectorFlags) -> Result<LaneSelector, CliError> {
    if flags.attempt_id.is_some() && (flags.repo.is_some() || flags.issue.is_some()) {
        return Err(CliError::usage(
            "provide either --attempt-id <UUID> or <REPO> <ISSUE>, not both",
        ));
    }
    if let Some(id) = flags.attempt_id {
        if id.trim().is_empty() {
            return Err(CliError::usage("--attempt-id must not be empty"));
        }
        return Ok(LaneSelector::AttemptId(id));
    }
    match (flags.repo, flags.issue) {
        (Some(repo), Some(issue)) if issue > 0 => Ok(LaneSelector::RepoIssue { repo, issue }),
        (Some(_), Some(0)) => Err(CliError::usage("issue number must be a positive integer")),
        _ => Err(CliError::usage(
            "provide --attempt-id <UUID> or <REPO> <ISSUE>",
        )),
    }
}

fn display_lane_target(
    v: JsonView<'_>,
    fallback_repo: Option<&str>,
    fallback_issue: Option<u64>,
) -> String {
    let repo =
        v.0.get("repo")
            .and_then(Value::as_str)
            .or(fallback_repo)
            .unwrap_or("?");
    let issue =
        v.0.get("issue")
            .and_then(Value::as_u64)
            .or(fallback_issue)
            .unwrap_or(0);
    format!("{repo}#{issue}")
}

fn parse_env_pairs(raw: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let Some((key, val)) = entry.split_once('=') else {
            return Err(CliError::usage("--env expects KEY=VALUE (missing '=')"));
        };
        if key.is_empty() {
            return Err(CliError::usage("--env key must not be empty"));
        }
        if key.contains('\0') || key.chars().any(char::is_whitespace) {
            return Err(CliError::usage(
                "--env key must not contain whitespace or NUL",
            ));
        }
        if val.contains('\0') {
            return Err(CliError::usage("--env value must not contain NUL"));
        }
        map.insert(key.to_owned(), val.to_owned());
    }
    Ok(map)
}

fn load_snapshot_source(
    fixture: Option<&PathBuf>,
    snapshot: Option<&PathBuf>,
) -> Result<Snapshot, CliError> {
    if let Some(path) = fixture {
        let text = fs::read_to_string(path).map_err(|e| {
            CliError::runtime(format!("failed to read fixture {}: {e}", path.display()))
        })?;
        return parse_fixture_snapshot_yaml(&text)
            .map_err(|e| CliError::runtime(format!("fixture {}: {e}", path.display())));
    }
    if let Some(path) = snapshot {
        let text = fs::read_to_string(path).map_err(|e| {
            CliError::runtime(format!("failed to read snapshot {}: {e}", path.display()))
        })?;
        return parse_snapshot_json(&text)
            .map_err(|e| CliError::runtime(format!("snapshot {}: {e}", path.display())));
    }
    Err(CliError::usage(
        "expected --fixture <path>, --snapshot <path>, or <repo>",
    ))
}

fn load_override_config(path: Option<&PathBuf>) -> Result<Option<String>, CliError> {
    match path {
        None => Ok(None),
        Some(p) => fs::read_to_string(p)
            .map(Some)
            .map_err(|e| CliError::runtime(format!("failed to read config {}: {e}", p.display()))),
    }
}

fn parse_running_arg(raw: Option<&str>, snapshot: &Snapshot) -> Result<HashSet<u64>, CliError> {
    let Some(text) = raw else {
        return Ok(HashSet::new());
    };
    if text.is_empty() {
        return Err(CliError::usage(
            "--running expects comma-separated positive issue numbers",
        ));
    }
    let open: HashSet<u64> = snapshot.issues.iter().map(|i| i.number).collect();
    let mut set = HashSet::new();
    for part in text.split(',') {
        let num = part
            .parse::<u64>()
            .ok()
            .filter(|&n| n >= 1)
            .ok_or_else(|| {
                CliError::usage("--running expects comma-separated positive issue numbers")
            })?;
        if !open.contains(&num) {
            return Err(CliError::usage(format!(
                "--running names #{num}, which is not an open issue"
            )));
        }
        set.insert(num);
    }
    Ok(set)
}

fn validate_today_opt(today: Option<&str>) -> Result<(), CliError> {
    if let Some(value) = today
        && !is_valid_calendar_date(value)
    {
        return Err(CliError::usage(format!(
            "--today expects a valid YYYY-MM-DD calendar date, got {value:?}"
        )));
    }
    Ok(())
}

fn goal_checked(result: Result<Value, RpcClientError>) -> Result<Result<Value, String>, CliError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(RpcClientError::Ipc(foreman_ipc::IpcError::Remote { code, message, .. }))
            if code == ERR_OUTSIDE_GOAL =>
        {
            Ok(Err(message))
        }
        Err(other) => Err(CliError::runtime(other.to_string())),
    }
}

fn call_launch(
    rpc: RpcOptions<'_>,
    params: &LaunchParams,
) -> Result<Result<Value, String>, CliError> {
    let timeout = launch_rpc_timeout(rpc.explicit_timeout, params.issues.len());
    let rpc = RpcOptions {
        explicit_timeout: Some(timeout),
        ..rpc
    };
    match rpc.call_unary_raw("launch", params) {
        Err(err @ RpcClientError::Ipc(foreman_ipc::IpcError::Timeout(_))) => {
            Err(CliError::runtime(format!(
                "{err}. Launch outcome is unknown. Run `foreman lanes {} --all` to inspect lane state before retrying.",
                params.repo
            )))
        }
        result => goal_checked(result),
    }
}

fn refuse(reason: &str) -> Result<i32, CliError> {
    let _ = writeln!(io::stderr().lock(), "foreman: {reason}");
    Ok(EXIT_FINDINGS)
}

#[derive(Clone, Copy)]
pub(crate) struct RpcOptions<'a> {
    pub(crate) json: bool,
    pub(crate) socket: Option<&'a Path>,
    pub(crate) explicit_timeout: Option<Duration>,
}

impl RpcOptions<'_> {
    pub(crate) fn default_timeout(&self) -> Duration {
        self.explicit_timeout.unwrap_or(DEFAULT_RPC_TIMEOUT)
    }

    pub(crate) fn call_unary<T: Serialize>(&self, op: &str, params: &T) -> Result<Value, CliError> {
        self.call_unary_with_read_timeout(op, params, self.default_timeout())
    }

    pub(crate) fn call_unary_raw<T: Serialize>(
        &self,
        op: &str,
        params: &T,
    ) -> Result<Value, RpcClientError> {
        let encoded = serde_json::to_value(params).map_err(|e| {
            RpcClientError::Ipc(foreman_ipc::IpcError::MalformedResponse(e.to_string()))
        })?;
        let path = resolve_socket_path(self.socket)?;
        let timeout = self.default_timeout();
        let mut client = RpcClient::connect(&path, Some(timeout), Some(timeout))?;
        client.call(op, encoded)
    }

    fn call_unary_with_read_timeout<T: Serialize>(
        &self,
        op: &str,
        params: &T,
        read_timeout: Duration,
    ) -> Result<Value, CliError> {
        let encoded = serde_json::to_value(params)
            .map_err(|e| CliError::runtime(format!("failed to encode RPC params: {e}")))?;
        let path =
            resolve_socket_path(self.socket).map_err(|e| CliError::runtime(e.to_string()))?;
        let mut client =
            RpcClient::connect(&path, Some(read_timeout), Some(self.default_timeout()))
                .map_err(|e| CliError::runtime(e.to_string()))?;
        client
            .call(op, encoded)
            .map_err(|e| CliError::runtime(e.to_string()))
    }

    fn connect_stream(&self) -> Result<RpcClient, CliError> {
        let path =
            resolve_socket_path(self.socket).map_err(|e| CliError::runtime(e.to_string()))?;
        RpcClient::connect(&path, None, Some(self.default_timeout()))
            .map_err(|e| CliError::runtime(e.to_string()))
    }
}

fn run_lint(rpc: RpcOptions<'_>, args: LintArgs) -> Result<i32, CliError> {
    let override_cfg = load_override_config(args.config.as_ref())?;
    if let Some(repo) = args.repo {
        let params = LintParams {
            repo,
            config_yaml: override_cfg,
        };
        let raw = rpc.call_unary("lint", &params)?;
        let report: LintResult = serde_json::from_value(raw)
            .map_err(|e| CliError::runtime(format!("invalid lint response: {e}")))?;
        let cli_json = json!({
            "repo": report.repo,
            "configSource": report.config_source,
            "findings": report.findings,
        });
        emit_result(rpc.json, &cli_json, || write_stdout_line(&report.rendered))?;
        return Ok(if report.has_errors {
            EXIT_FINDINGS
        } else {
            EXIT_OK
        });
    }

    let snapshot = load_snapshot_source(args.fixture.as_ref(), args.snapshot.as_ref())?;
    let report = lint_snapshot(&snapshot, override_cfg.as_deref());

    emit_result(rpc.json, &report.to_cli_json(), || {
        write_stdout_line(&format_lint(&snapshot, &report))
    })?;
    Ok(if report.has_errors() {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

fn run_plan(rpc: RpcOptions<'_>, args: PlanArgs) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;

    if let Some(repo) = args.repo {
        if args.running.is_some() || args.config.is_some() {
            return Err(CliError::usage(
                "--running and --config are only supported in offline --fixture/--snapshot mode",
            ));
        }
        let goal = args
            .goal
            .resolve_online(rpc, &repo, args.today.as_deref())?
            .into_wire()?;
        let params = RepoScopeParams {
            repo,
            goal,
            today: args.today,
        };
        let result = rpc.call_unary("plan", &params)?;
        let has_invalid = JsonView(&result).bool("has_invalid", false);
        let plan_val = result
            .get("plan")
            .ok_or_else(|| CliError::runtime("daemon plan response missing `plan`"))?;
        emit_result(rpc.json, plan_val, || {
            let plan: Plan = serde_json::from_value(plan_val.clone())
                .map_err(|e| CliError::runtime(format!("invalid plan payload: {e}")))?;
            write_stdout_line(&format_plan_with_closure(&plan))
        })?;
        return Ok(if has_invalid { EXIT_FINDINGS } else { EXIT_OK });
    }

    let snapshot = load_snapshot_source(args.fixture.as_ref(), args.snapshot.as_ref())?;
    let override_cfg = load_override_config(args.config.as_ref())?;
    let running = parse_running_arg(args.running.as_deref(), &snapshot)?;
    let today = args.today.unwrap_or_else(|| {
        snapshot
            .fetched_at
            .get(..10)
            .unwrap_or("1970-01-01")
            .to_owned()
    });
    let goal = args
        .goal
        .resolve(&snapshot.repo, || {
            Ok(
                derive_states(&snapshot, override_cfg.as_deref(), &running, &today, None)
                    .into_iter()
                    .map(|row| TargetState {
                        number: row.number,
                        state: row.state,
                        reasons: row.reasons,
                    })
                    .collect(),
            )
        })?
        .goal;
    let scope = goal
        .as_ref()
        .map(|goal| resolve_goal(&snapshot, goal).map_err(|e| CliError::runtime(e.to_string())))
        .transpose()?;

    let mut inputs = PlanInputs::new(today);
    inputs.override_config = override_cfg.as_deref();
    inputs.load = Some(PlanLoad {
        capacity: None,
        designer_capacity: None,
        running: running.clone(),
        diagnostics: Vec::new(),
    });
    inputs.running = running;
    inputs.scope = scope;

    let (mut plan, states) =
        plan_with_states(&snapshot, &inputs).map_err(|e| CliError::runtime(e.to_string()))?;
    if let (Some(goal), Some(progress)) = (goal.as_ref(), plan.goal.as_mut())
        && progress.outcome == GoalOutcome::Completed
    {
        progress.closure_review = Some(offline_goal_closure_review(&snapshot, goal));
    }
    let has_invalid = states.iter().any(|s| s.state == DerivedState::Invalid);
    emit_result(rpc.json, &plan, || {
        write_stdout_line(&format_plan_with_closure(&plan))
    })?;
    Ok(if has_invalid { EXIT_FINDINGS } else { EXIT_OK })
}

fn format_plan_with_closure(plan: &Plan) -> String {
    let formatted = format_plan(plan);
    let Some(review) = plan
        .goal
        .as_ref()
        .and_then(|goal| goal.closure_review.as_ref())
    else {
        return formatted;
    };
    let issues_text = |issues: &[u64]| {
        issues
            .iter()
            .map(|number| format!("#{number}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (status, detail) = match review {
        GoalClosureReview::NotNeeded { reason } => ("not-needed", reason.to_string()),
        GoalClosureReview::Owed { issues, .. } => ("owed", issues_text(issues)),
        GoalClosureReview::Recorded { issues, .. } => ("recorded", issues_text(issues)),
        GoalClosureReview::Unavailable { reason } => {
            let (GoalClosureUnavailableReason::Transient { detail, .. }
            | GoalClosureUnavailableReason::Permanent { detail }) = reason;
            ("unavailable", detail.clone())
        }
    };
    format!("{formatted}\nClosure review: {status} — {detail}")
}

fn run_ping(rpc: RpcOptions<'_>) -> Result<i32, CliError> {
    let result = rpc.call_unary("ping", &json!({}))?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman ping: ok version={} pid={} uptime={}s",
            v.str("version", "?"),
            v.u64("pid"),
            v.u64("uptime_secs")
        )
    })
}

fn run_register(rpc: RpcOptions<'_>, args: RegisterArgs) -> Result<i32, CliError> {
    let params = RegisterRepoParams {
        repo: args.repo,
        checkout_path: args.checkout_path,
        default_branch: args.default_branch,
        default_sha: args.default_sha,
        config_yaml: load_override_config(args.config.as_ref())?,
        config_sha: args.config_sha,
    };
    let result = rpc.call_unary("repo.register", &params)?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman register {}: branch={} sha={}",
            v.ptr_str("/repo/repo", &params.repo),
            v.ptr_str("/repo/default_branch", "?"),
            v.ptr_str("/repo/default_sha", "-")
        )
    })
}

fn with_resolved_targets(mut result: Value, targets: &[ResolvedTarget]) -> Value {
    if !targets.is_empty() {
        result["resolved_targets"] = json!(targets);
    }
    result
}

fn run_bootstrap(rpc: RpcOptions<'_>, args: BootstrapArgs) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;

    let mut resolved = args.goal.with_target(args.target.target).resolve_online(
        rpc,
        &args.repo,
        args.today.as_deref(),
    )?;
    let targets = std::mem::take(&mut resolved.targets);
    let goal = resolved.into_wire()?;
    let params = RepoScopeParams {
        repo: args.repo,
        goal,
        today: args.today,
    };
    if args.startup {
        let result = with_resolved_targets(rpc.call_unary("bootstrap.startup", &params)?, &targets);
        let code = emit_json_or(rpc.json, &result, || {
            let v = JsonView(&result);
            format!(
                "foreman bootstrap {}: lanes={} notices={} actions={} ready={} cursor={}",
                v.ptr_str("/repo/repo", &params.repo),
                v.arr_len("lanes"),
                v.arr_len("notices"),
                v.arr_len("actions"),
                JsonView(&result["readiness"]).bool("ready", false),
                v.i64("event_cursor")
            )
        })?;
        coordinator_label::label_this_terminal(&params.repo);
        return Ok(code);
    }
    let result = with_resolved_targets(rpc.call_unary("bootstrap", &params)?, &targets);
    emit_result(rpc.json, &result, || {
        let v = JsonView(&result);
        write_stdout_line(&format!(
            "foreman bootstrap {}: lanes={} notices={} pr_attention={} cursor={}",
            v.ptr_str("/repo/repo", &params.repo),
            v.arr_len("lanes"),
            v.arr_len("notices"),
            v.arr_len("pr_attention"),
            v.i64("event_cursor")
        ))?;
        if let Some(plan_val) = result.get("plan") {
            let plan: Plan = serde_json::from_value(plan_val.clone())
                .map_err(|e| CliError::runtime(format!("invalid plan payload: {e}")))?;
            write_stdout_line(&format_plan(&plan))?;
        }
        Ok(())
    })?;
    Ok(EXIT_OK)
}

fn run_launch(rpc: RpcOptions<'_>, args: LaunchArgs) -> Result<i32, CliError> {
    let account = LaneAccount::from_str(&args.account).map_err(|_| {
        CliError::usage(format!(
            "--account expects 'primary' or 'routed', got {:?}",
            args.account
        ))
    })?;
    if args.issues.contains(&0) {
        return Err(CliError::usage("issue numbers must be positive integers"));
    }
    if let Some(ref route) = args.route
        && route.trim().is_empty()
    {
        return Err(CliError::usage("--route must not be empty"));
    }
    let exec = args.exec.resolve()?;
    let goal = args
        .goal
        .resolve_online(rpc, &args.repo, None)?
        .into_wire()?;
    let params = LaunchParams {
        repo: args.repo,
        issues: args.issues,
        account,
        route: args.route.unwrap_or_else(|| "default".to_owned()),
        dry_run: args.dry_run,
        command: exec.command,
        args: exec.args,
        base_sha: args.base_sha,
        env: exec.env,
        goal,
    };
    let result = match call_launch(rpc, &params)? {
        Ok(result) => result,
        Err(reason) => return refuse(&reason),
    };
    emit_result(rpc.json, &result, || {
        let v = JsonView(&result);
        let prefix = if v.bool("dry_run", false) {
            "dry-run launch"
        } else {
            "launched"
        };
        let items = v.arr("launched");
        write_stdout_line(&format!(
            "foreman {prefix} {} ({} lane(s)):",
            params.repo,
            items.len()
        ))?;
        for item in items {
            let iv = JsonView(item);
            write_stdout_line(&format!(
                "  #{} state={} attempt={}",
                iv.u64("issue"),
                iv.str("state", "?"),
                iv.str("attempt_id", "?")
            ))?;
        }
        Ok(())
    })?;
    Ok(EXIT_OK)
}

fn run_park_armed(rpc: RpcOptions<'_>, args: ParkArmedArgs) -> Result<i32, CliError> {
    let selector = selector_from_flags(args.selector)?;
    if args.pr == 0 {
        return Err(CliError::usage("--pr must be a positive integer"));
    }
    let (attempt_id, repo, issue) = selector.into_wire_parts();
    let params = ParkArmedParams {
        attempt_id,
        repo,
        issue,
        pr_number: args.pr,
    };
    let result = rpc.call_unary("lane.park_armed", &params)?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        let target = display_lane_target(v, params.repo.as_deref(), params.issue);
        let attempt = v.str("attempt_id", params.attempt_id.as_deref().unwrap_or("?"));
        format!(
            "foreman park-armed {target} (pr #{}): state={} attempt={attempt}",
            args.pr,
            v.str("state", "?")
        )
    })
}

fn run_events(rpc: RpcOptions<'_>, args: EventsArgs) -> Result<i32, CliError> {
    let mut client = rpc.connect_stream()?;
    let params = serde_json::to_value(EventsSubscribeParams {
        repo: args.repo,
        since_seq: args.since,
        limit: args.limit,
        batch_window_ms: args.batch_ms.or(args.wait_batch.then_some(250)),
        max_wait_secs: args.max_wait_secs.or(args.wait_batch.then_some(1800)),
    })
    .map_err(|e| CliError::runtime(format!("failed to encode RPC params: {e}")))?;
    let mut stdout = io::stdout().lock();

    let stream_res = client.call_stream("events.subscribe", params, |chunk| {
        if rpc.json {
            let line = serde_json::to_string(&chunk).map_err(io::Error::other)?;
            writeln!(stdout, "{line}")?;
        } else {
            let v = JsonView(&chunk);
            writeln!(
                stdout,
                "[seq={}] {} {}",
                v.i64("seq"),
                v.str("repo", "_global"),
                v.ptr_str("/event/type", "unknown")
            )?;
        }
        stdout.flush()
    });

    match stream_res {
        Ok(_) => Ok(EXIT_OK),
        Err(err) if err.is_sink_broken_pipe() => Ok(EXIT_OK),
        Err(err) => Err(CliError::runtime(err.to_string())),
    }
}

fn health_series(series: &Value) -> String {
    let result = |key: &str| {
        let result = JsonView(series.get(key).filter(|result| !result.is_null())?);
        let commit = result.str("commit", "?");
        let commit = commit.get(..7).unwrap_or(commit);
        Some(format!("{} {commit}", result.str("status", "?")))
    };
    let mut line = format!("latest {}", result("latest").unwrap_or("none".into()));
    if let Some(completed) = result("last_completed") {
        line.push_str(&format!(", last completed {completed}"));
    }
    let passed = series.pointer("/last_completed/status") == Some(&Value::from("passed"));
    if let Some(incident) = series
        .pointer("/last_completed/incident/commit")
        .and_then(Value::as_str)
        .filter(|_| passed)
    {
        let commit = incident.get(..7).unwrap_or(incident);
        line.push_str(&format!(", open failure {commit}"));
    }
    line
}

fn main_health_line(repo: &Value) -> Option<String> {
    let health = repo.get("main_health").filter(|health| !health.is_null())?;
    let v = JsonView(repo);
    let mut line = format!(
        "  {} {} health (advisory): {}",
        v.str("repo", "?"),
        v.str("default_branch", "?"),
        health_series(health)
    );
    if let Some(release) = health.get("release").filter(|release| !release.is_null()) {
        line.push_str(&format!("; release: {}", health_series(release)));
    }
    Some(line)
}

fn run_status(rpc: RpcOptions<'_>, args: StatusArgs) -> Result<i32, CliError> {
    let result = rpc.call_unary("status", &StatusParams { repo: args.repo })?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        let mut line = format!(
            "foreman status: repos={} active_lanes={} open_notices={} cursor={} uptime={}s",
            v.arr_len("repos"),
            v.arr_len("lanes"),
            v.arr_len("open_notices"),
            v.i64("event_cursor"),
            v.u64("uptime_secs")
        );
        if let Some(gov) = result.get("governor") {
            let gv = JsonView(gov);
            line.push_str(&format!(
                " pressure={} coding={}/{} builds={}/{}",
                gv.ptr_str("/pressure/level", "?"),
                gv.u64("active_coding_lanes"),
                gv.u64("max_active_coding"),
                gv.0.pointer("/build_slots/active_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                gv.0.pointer("/build_slots/max_slots")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ));
            let exhausted = gv.arr_len("active_route_exhaustions");
            if exhausted > 0 {
                line.push_str(&format!(" exhausted_routes={exhausted}"));
            }
        }
        for health in v.arr("repos").iter().filter_map(main_health_line) {
            line.push('\n');
            line.push_str(&health);
        }
        line
    })
}

fn run_reconcile(rpc: RpcOptions<'_>, args: ReconcileArgs) -> Result<i32, CliError> {
    let goal = args
        .goal
        .resolve_online(rpc, &args.repo, None)?
        .into_wire()?;
    let params = ReconcileParams {
        repo: args.repo,
        goal,
    };
    let result = rpc.call_unary("reconcile", &params)?;
    let v = JsonView(&result);
    let actions = v.arr("actions");
    let action_count = actions
        .iter()
        .filter(|action| {
            action["action"] != "review_notice"
                || !matches!(action["kind"].as_str(), Some("info" | "health"))
        })
        .count();
    emit_result(rpc.json, &result, || {
        write_stdout_line(&format!(
            "foreman reconcile {}: {action_count} owed action(s)",
            params.repo
        ))?;
        for action in actions {
            let kind = JsonView(action).str("action", "unknown");
            write_stdout_line(&format!("  - {kind}: {action}"))?;
        }
        Ok(())
    })?;
    Ok(if action_count > 0 {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

fn run_verify(rpc: RpcOptions<'_>, args: VerifyArgs) -> Result<i32, CliError> {
    let params = VerifyParams {
        repo: args.repo,
        dry_run: args.dry_run,
    };
    let result = rpc.call_unary("verify", &params)?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman {} {}: {} lane(s) verified",
            dry_label(v.bool("dry_run", args.dry_run), "verify"),
            params.repo,
            v.arr_len("verified")
        )
    })
}

fn run_stop(rpc: RpcOptions<'_>, args: StopArgs) -> Result<i32, CliError> {
    let selector = selector_from_flags(args.selector)?;
    if let Some(ms) = args.grace_ms
        && ms > MAX_STOP_GRACE_MS
    {
        return Err(CliError::usage(format!(
            "--grace-ms must be <= {MAX_STOP_GRACE_MS}, got {ms}"
        )));
    }
    let action = if args.kill {
        WireStopAction::Kill
    } else if args.term {
        WireStopAction::Term
    } else {
        WireStopAction::TermThenKill
    };
    let (attempt_id, repo, issue) = selector.into_wire_parts();
    let read_timeout = match (rpc.explicit_timeout, args.grace_ms) {
        (Some(explicit), _) => explicit,
        (None, Some(grace_ms)) => {
            Duration::from_millis(grace_ms).saturating_add(DEFAULT_RPC_TIMEOUT)
        }
        (None, None) => DEFAULT_RPC_TIMEOUT,
    };
    let params = StopParams {
        attempt_id,
        repo,
        issue,
        action: Some(action),
        grace_ms: args.grace_ms,
        dry_run: args.dry_run,
    };
    let result = rpc.call_unary_with_read_timeout("stop", &params, read_timeout)?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman {} {}: state={}",
            dry_label(v.bool("dry_run", args.dry_run), "stop"),
            display_lane_target(v, params.repo.as_deref(), params.issue),
            v.str("new_state", "?")
        )
    })
}

fn attempt_repo(rpc: RpcOptions<'_>, attempt_id: &str) -> Result<String, CliError> {
    let params = LaneDetailParams {
        attempt_id: attempt_id
            .parse()
            .map_err(|_| CliError::usage("--attempt-id expects a UUID"))?,
        cursor: None,
        max_response_bytes: Some(MAX_CONTROL_FRAME_BYTES),
    };
    let detail: LaneDetailResult =
        serde_json::from_value(rpc.call_unary("observability.lane_detail", &params)?)
            .map_err(|e| CliError::runtime(format!("invalid lane_detail response: {e}")))?;
    Ok(detail.lane.repo)
}

fn run_resume(rpc: RpcOptions<'_>, args: ResumeArgs) -> Result<i32, CliError> {
    let selector = selector_from_flags(args.selector)?;
    let reason = LaneResumeReason::from_str(&args.reason).map_err(|_| {
        CliError::usage(format!(
            "invalid --reason {:?}; expected one of conflict, check_failed, review_changes_requested, stalled, manual, retry",
            args.reason
        ))
    })?;
    let exec = args.exec.resolve()?;
    let (attempt_id, repo, issue) = selector.into_wire_parts();
    let target_repo = match (&repo, &attempt_id) {
        (None, Some(id)) if args.goal.has_targets() => Some(attempt_repo(rpc, id)?),
        _ => repo.clone(),
    };
    let goal = args
        .goal
        .resolve_online(rpc, target_repo.as_deref().unwrap_or_default(), None)?
        .into_wire()?;
    let params = ResumeParams {
        attempt_id,
        repo,
        issue,
        reason,
        command: exec.command,
        args: exec.args,
        env: exec.env,
        dry_run: args.dry_run,
        goal,
        resume_note: None,
    };
    let result = match goal_checked(rpc.call_unary_raw("resume", &params))? {
        Ok(result) => result,
        Err(reason) => return refuse(&reason),
    };
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman {} {}: state={} reason={reason}",
            dry_label(v.bool("dry_run", args.dry_run), "resume"),
            display_lane_target(v, params.repo.as_deref(), params.issue),
            v.str("new_state", "?")
        )
    })
}

fn run_notify(rpc: RpcOptions<'_>, args: NotifyArgs) -> Result<i32, CliError> {
    if let Some(notice_id) = args.ack {
        return run_notice_ack(rpc, notice_id, args.dry_run);
    }
    let (Some(repo), Some(kind), Some(message)) = (args.repo, args.kind, args.message) else {
        return Err(CliError::usage(
            "notify requires <REPO>, --kind and --message, or --ack",
        ));
    };
    let kind = NoticeKind::from_str(&kind).map_err(|_| {
        CliError::usage(format!(
            "invalid --kind {kind:?}; expected one of info, warning, action_required, stall, health, release, rate_limit"
        ))
    })?;
    if message.trim().is_empty() {
        return Err(CliError::usage("--message must not be empty"));
    }
    if args.issue == Some(0) {
        return Err(CliError::usage("--issue must be a positive integer"));
    }
    if args.pr == Some(0) {
        return Err(CliError::usage("--pr must be a positive integer"));
    }
    let params = NotifyParams {
        repo,
        kind,
        message,
        issue: args.issue,
        pr: args.pr,
        dry_run: args.dry_run,
    };
    let result = rpc.call_unary("notify", &params)?;
    emit_json_or(rpc.json, &result, || {
        let v = JsonView(&result);
        format!(
            "foreman {} {}: id={} kind={kind}",
            dry_label(v.bool("dry_run", args.dry_run), "notify"),
            params.repo,
            v.ptr_str("/notice/notice_id", "?")
        )
    })
}

fn run_doctor(
    rpc: RpcOptions<'_>,
    args: DoctorArgs,
    mut opts: DoctorOptions,
) -> Result<i32, CliError> {
    validate_socket_override("--run-dir", args.run_dir.as_deref())?;
    opts.strict = args.strict;
    opts.run_dir = args.run_dir.unwrap_or(opts.run_dir);
    opts.skip_tailscale = args.skip_tailscale;
    opts.skip_seatbelt = args.skip_seatbelt;
    opts.socket = rpc.socket.map(Path::to_path_buf);
    opts.timeout = rpc.explicit_timeout.unwrap_or(opts.timeout);
    let report = run_doctor_checks(&opts);
    emit_result(rpc.json, &report, || {
        write_stdout_line(&report.format_human())
    })?;
    Ok(report.exit_code())
}

/// Parses arguments from `std::env::args_os()` and executes the `foreman` CLI, returning its exit code.
pub fn run() -> i32 {
    run_cli(DoctorOptions::default())
}

#[cfg(feature = "test-support")]
pub fn run_with_doctor_host_paths(host_paths: DoctorHostPaths) -> i32 {
    run_cli(DoctorOptions::for_e2e(host_paths))
}

fn run_cli(doctor_defaults: DoctorOptions) -> i32 {
    let mut args = std::env::args_os();
    let program = args.next();
    let first = args.next();
    if first.as_deref() == Some(OsStr::new(upgrade::ELEVATED_COMMAND)) {
        return upgrade::run_elevated(args);
    }
    let second = args.next();
    let version = match (first.as_deref(), second.as_deref(), args.len()) {
        (Some(flag), None, 0) if is_version_flag(flag) => Some(false),
        (Some(first), Some(second), 0)
            if (is_version_flag(first) && second == "--json")
                || (first == "--json" && is_version_flag(second)) =>
        {
            Some(true)
        }
        _ => None,
    };
    if let Some(json) = version {
        return emit_version(json).unwrap_or_else(|err| emit_cli_error("foreman", &err, json));
    }
    run_from_with_doctor_options(
        program.into_iter().chain(first).chain(second).chain(args),
        doctor_defaults,
    )
}

fn is_version_flag(arg: &OsStr) -> bool {
    matches!(arg.to_str(), Some("--version" | "-v" | "-V"))
}

/// Parses arguments from `args` (including `argv[0]`) and executes the `foreman` CLI, returning its exit code.
pub fn run_from<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_from_with_doctor_options(args, DoctorOptions::default())
}

fn run_from_with_doctor_options<I, T>(args: I, doctor_defaults: DoctorOptions) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return match err.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    EXIT_OK
                }
                _ => EXIT_USAGE_OR_ERROR,
            };
        }
    };

    if cli.version {
        return match run_version(&cli) {
            Ok(code) => code,
            Err(err) => emit_cli_error("foreman", &err, cli.json),
        };
    }

    let Some(command) = cli.command else {
        let err = CliError::usage("a subcommand is required (run `foreman --help` for usage)");
        return emit_cli_error("foreman", &err, cli.json);
    };

    if let Err(err) = validate_socket_override("--socket", cli.socket.as_deref()) {
        return emit_cli_error("foreman", &err, cli.json);
    }
    let explicit_timeout = match resolve_timeout_ms(cli.timeout_ms) {
        Ok(t) => t,
        Err(err) => return emit_cli_error("foreman", &err, cli.json),
    };
    let rpc = RpcOptions {
        json: cli.json,
        socket: cli.socket.as_deref(),
        explicit_timeout,
    };

    match dispatch(rpc, command, doctor_defaults) {
        Ok(code) => code,
        Err(err) => emit_cli_error("foreman", &err, cli.json),
    }
}

fn run_version(cli: &Cli) -> Result<i32, CliError> {
    if cli.command.is_some() || cli.socket.is_some() || cli.timeout_ms.is_some() {
        return Err(CliError::usage("--version accepts only --json"));
    }
    emit_version(cli.json)
}

fn emit_version(json: bool) -> Result<i32, CliError> {
    if json {
        emit_result(
            true,
            &json!({
                "version": env!("CARGO_PKG_VERSION"),
                "contract": 2,
                "snapshotFormats": [1],
            }),
            || Ok(()),
        )
        .map(|()| EXIT_OK)
    } else {
        write_stdout_line(&format!(
            "foreman {} (contract 2, snapshot format 1)",
            env!("CARGO_PKG_VERSION")
        ))
        .map(|()| EXIT_OK)
    }
}

fn dispatch(
    rpc: RpcOptions<'_>,
    command: Command,
    doctor_defaults: DoctorOptions,
) -> Result<i32, CliError> {
    match command {
        Command::Lint(args) => run_lint(rpc, args),
        Command::Plan(args) => run_plan(rpc, args),
        Command::Ping => run_ping(rpc),
        Command::Register(args) => run_register(rpc, args),
        Command::Bootstrap(args) => run_bootstrap(rpc, args),
        Command::Launch(args) => run_launch(rpc, args),
        Command::ParkArmed(args) => run_park_armed(rpc, args),
        Command::Events(args) => run_events(rpc, args),
        Command::Status(args) => run_status(rpc, args),
        Command::Reconcile(args) => run_reconcile(rpc, args),
        Command::Verify(args) => run_verify(rpc, args),
        Command::Stop(args) => run_stop(rpc, args),
        Command::Resume(args) => run_resume(rpc, args),
        Command::Notify(args) => run_notify(rpc, args),
        Command::Exec(args) => exec::run_exec(rpc, args),
        Command::Doctor(args) => run_doctor(rpc, args, doctor_defaults),
        Command::Authority(args) => run_authority(rpc, args),
        Command::Alert(args) => run_alert(rpc, args),
        Command::FounderNotice(args) => run_founder_notice(rpc, args),
        Command::FounderApproval(args) => run_founder_approval(rpc, args),
        Command::Capacity(args) => run_capacity(rpc, args),
        Command::CapacityClear(args) => run_capacity_clear(rpc, args),
        Command::Quota(args) => run_quota(rpc, args),
        Command::RouteExhaust(args) => run_route_exhaust(rpc, args),
        Command::Finding(args) => run_finding(rpc, args),
        Command::IssueWrite(args) => run_issue_write(rpc, *args),
        Command::Decide(args) => run_decide(rpc, args),
        Command::Hold(args) => run_hold(rpc, args),
        Command::PrClose(args) => run_pr_close(rpc, args),
        Command::PrReady(args) => run_pr_ready(rpc, args),
        Command::Rearm(args) => run_rearm(rpc, args),
        Command::Disarm(args) => run_disarm(rpc, args),
        Command::Retire(args) => run_retire(rpc, args),
        Command::Design(args) => run_design(rpc, args),
        Command::IssueIntake(args) => run_issue_intake(rpc, args),
        Command::Refine(args) => run_refine(rpc, *args),
        Command::Measure(args) => run_measure(rpc, args),
        Command::Check { action } => check::run(rpc, action),
        Command::Context(args) => run_context(rpc.json, args),
        Command::Skills { action } => skills::run(rpc.json, action),
        Command::Roles { action } => roles::run(rpc.json, action),
        Command::Routes(args) => run_routes(rpc.json, args),
        Command::CiProfile(args) => run_ci_profile(rpc.json, args),
        Command::RelayGh(args) => relay_gh::run(rpc, args),
        Command::LaneGhWrapper(args) => lane_gh_wrapper::run(rpc.json, args),
        Command::Upgrade(args) => run_upgrade(rpc, args),
        Command::State(args) => run_state(rpc, args),
        Command::Config(args) => run_config(rpc, args),
        Command::Lanes(args) => run_lanes(rpc, args),
        Command::Logs(args) => run_logs(rpc, args),
        Command::DebugBundle(args) => run_debug_bundle(rpc, &args),
        Command::Telemetry { action } => run_telemetry(rpc, &action),
        Command::Activity(args) => run_activity(rpc, args),
        Command::Handover(args) => run_handover(rpc, args),
        Command::RecoveryPrompt(args) => run_recovery_prompt(rpc, args),
        Command::Init(args) => run_init(rpc, args),
        Command::ProjectSync(args) => run_project_sync(rpc, args),
        Command::RunDiagnostic(args) => run_diagnostic(rpc, args),
    }
}
