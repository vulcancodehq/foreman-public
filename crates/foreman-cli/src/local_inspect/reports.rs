use std::path::PathBuf;

use clap::Args;
use foreman_ipc::cli::{CliError, emit_json_or, emit_result, write_stdout_line};
use foreman_protocol::{
    ActivityReportParams, ActivityReportResult, EXIT_OK, HandoverParams, HandoverResult,
    RecoveryPromptParams, RecoveryPromptResult, RepoLanesParams, RepoLanesResult,
};

use super::{context::detect_git_repo_info, resolve_cwd};
use crate::goal_flags::GoalFlags;
use crate::{IssueTarget, RpcOptions, validate_today_opt};

#[derive(Debug, Args)]
pub(crate) struct LanesArgs {
    /// Repository slug (`owner/name`).
    #[arg(value_name = "REPO")]
    repo: String,
    /// Include terminal (`exited`, `merged`, `retired`) lane attempts as well as active lanes.
    #[arg(long)]
    all: bool,
}

pub(crate) fn run_lanes(rpc: RpcOptions<'_>, args: LanesArgs) -> Result<i32, CliError> {
    let params = RepoLanesParams {
        repo: args.repo,
        all: args.all,
    };
    let raw = rpc.call_unary("repo.lanes", &params)?;
    let res: RepoLanesResult = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid repo.lanes response: {e}")))?;
    emit_json_or(rpc.json, &res, || {
        let mut lines = vec![format!(
            "{}: {} {} lane(s)",
            res.repo,
            res.lanes.len(),
            if res.all { "total" } else { "active" }
        )];
        for lane in &res.lanes {
            let pr = lane
                .pr_number
                .map(|n| format!(" PR #{n}"))
                .unwrap_or_default();
            lines.push(format!(
                "  #{} [{}] attempt {} route={} account={}{pr}",
                lane.issue,
                lane.state.as_str(),
                lane.attempt_num,
                lane.route,
                lane.account.as_str()
            ));
        }
        lines.join("\n")
    })
}

#[derive(Debug, Args)]
pub(crate) struct ActivityArgs {
    /// Start of activity window (`YYYY-MM-DD` or RFC 3339; default: last 24h).
    #[arg(long, value_name = "ISO|DATE")]
    since: Option<String>,
    /// Optional repository slug (`owner/name`) filter.
    #[arg(long, value_name = "REPO")]
    repo: Option<String>,
    /// Maximum rows per table (1..=1000, default: 200).
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
}

pub(crate) fn run_activity(rpc: RpcOptions<'_>, args: ActivityArgs) -> Result<i32, CliError> {
    if args.limit == Some(0) {
        return Err(CliError::usage("--limit must be a positive integer"));
    }
    let params = ActivityReportParams {
        since: args.since,
        repo: args.repo,
        limit: args.limit,
    };
    let raw = rpc.call_unary("activity.report", &params)?;
    let res: ActivityReportResult = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid activity.report response: {e}")))?;
    emit_json_or(rpc.json, &res, || {
        let mut lines = vec![format!(
            "foreman activity {} .. {} (lanes={}, events={}, truncated={})",
            res.since, res.until, res.total_lanes.total, res.total_events, res.truncated
        )];
        for r in &res.repos {
            lines.push(format!(
                "  {}: lanes={} (running={}, merged={}, exited={}), events={}",
                r.repo,
                r.lanes.total,
                r.lanes.running,
                r.lanes.merged,
                r.lanes.exited,
                r.event_count
            ));
        }
        lines.join("\n")
    })
}

#[derive(Debug, Args)]
pub(crate) struct HandoverArgs {
    /// Repository slug (`owner/name`).
    #[arg(value_name = "REPO")]
    repo: String,
    #[command(flatten)]
    target: IssueTarget,
    #[command(flatten)]
    goal: GoalFlags,
    /// Override reference calendar date (`YYYY-MM-DD`).
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
}

pub(crate) fn run_handover(rpc: RpcOptions<'_>, args: HandoverArgs) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;
    let goal = args
        .target
        .into_goal(rpc, &args.repo, args.goal, args.today.as_deref())?;
    let params = HandoverParams {
        repo: args.repo,
        goal,
        today: args.today,
    };
    let raw = rpc.call_unary("handover.generate", &params)?;
    let res: HandoverResult = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid handover.generate response: {e}")))?;
    emit_result(rpc.json, &res, || write_stdout_line(&res.markdown))?;
    Ok(EXIT_OK)
}

#[derive(Debug, Args)]
pub(crate) struct RecoveryPromptArgs {
    /// Repository slug (`owner/name`; auto-detected from git origin when omitted).
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[command(flatten)]
    target: IssueTarget,
    #[command(flatten)]
    goal: GoalFlags,
    /// Working directory used to detect git origin when `<REPO>` is omitted.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
    /// Override reference calendar date (`YYYY-MM-DD`).
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
}

pub(crate) fn run_recovery_prompt(
    rpc: RpcOptions<'_>,
    args: RecoveryPromptArgs,
) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;
    let repo = match args.repo {
        Some(r) => r,
        None => {
            let cwd = resolve_cwd(args.cwd.as_deref())?;
            detect_git_repo_info(&cwd)?.repo.ok_or_else(|| {
                CliError::usage(
                    "unable to detect repository from git origin; pass <REPO> explicitly",
                )
            })?
        }
    };
    let goal = args
        .target
        .into_goal(rpc, &repo, args.goal, args.today.as_deref())?;
    let params = RecoveryPromptParams {
        repo,
        goal,
        today: args.today,
    };
    let raw = rpc.call_unary("recovery_prompt.generate", &params)?;
    let res: RecoveryPromptResult = serde_json::from_value(raw).map_err(|e| {
        CliError::runtime(format!("invalid recovery_prompt.generate response: {e}"))
    })?;
    emit_result(rpc.json, &res, || write_stdout_line(&res.prompt))?;
    Ok(EXIT_OK)
}
