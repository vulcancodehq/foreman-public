use std::path::PathBuf;

use clap::Args;
use foreman_ipc::cli::{CliError, emit_json_or, emit_result, write_stdout_line};
use foreman_protocol::{
    ActivityReportParams, ActivityReportResult, ActivitySloSummary, AdmissionLogStatus, EXIT_OK,
    HandoverParams, HandoverResult, RecoveryPromptParams, RecoveryPromptResult, RepoLanesParams,
    RepoLanesResult,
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
    /// Add how long eligible work had no running lane, and how refinement attempts ended.
    #[arg(long)]
    slo: bool,
    /// `foremand` log with the admission evidence (default: the log of its LaunchAgent).
    #[arg(long, value_name = "PATH", requires = "slo")]
    admission_log: Option<PathBuf>,
}

const ADMISSION_LOG: &str = "Library/Logs/foreman/foremand.out.log";

fn admission_log(given: Option<PathBuf>) -> Result<Option<PathBuf>, CliError> {
    match given {
        Some(path) => std::path::absolute(&path).map(Some).map_err(|error| {
            CliError::usage(format!(
                "invalid --admission-log {}: {error}",
                path.display()
            ))
        }),
        None => Ok(std::env::home_dir().map(|home| home.join(ADMISSION_LOG))),
    }
}

fn slo_lines(slo: &ActivitySloSummary) -> Vec<String> {
    let ratio = (slo.zero_active_eligible_ratio).map_or("unknown".to_owned(), |ratio| {
        format!("{:.1}%", ratio * 100.0)
    });
    let evidence = match slo.admission_log {
        AdmissionLogStatus::Read => format!(
            "{} admission records, {} malformed",
            slo.admission_records, slo.malformed_records
        ),
        AdmissionLogStatus::NotGiven => "no admission log given".to_owned(),
        AdmissionLogStatus::Unreadable => "admission log unreadable".to_owned(),
    };
    let work = &slo.refinements;
    let counts = |counts: &std::collections::BTreeMap<String, u64>| {
        let counts: Vec<_> = counts
            .iter()
            .map(|(name, n)| format!("{name}={n}"))
            .collect();
        if counts.is_empty() {
            "none".to_owned()
        } else {
            counts.join(", ")
        }
    };
    let mut lines = vec![format!(
        "  zero-lane idle: {ratio} ({:.1} of {:.1} eligible minutes; {:.1} minutes unknown; {evidence})",
        slo.zero_active_eligible_minutes, slo.all_in_session_eligible_minutes, slo.unknown_minutes
    )];
    if let (Some(ready), Some(awaiting)) = (
        slo.ready_unlaunched_minutes,
        slo.awaiting_refinement_minutes,
    ) {
        lines.push(format!(
            "  zero-lane breakdown: {ready:.1} minutes ready but unlaunched; {awaiting:.1} minutes awaiting refinement"
        ));
    }
    lines.extend([
        format!(
            "  barrier delay: {:.1} minutes in {} event(s)",
            slo.barrier_delay_minutes, slo.barrier_delay_events
        ),
        format!(
            "  refinement attempts: {} ({} dry runs); outcomes: {}; failures: {}",
            work.attempts,
            work.dry_runs,
            counts(&work.outcomes),
            counts(&work.failure_codes)
        ),
    ]);
    for (stage, latency) in [
        ("preview", work.preview),
        ("apply", work.apply),
        ("total", work.total),
    ] {
        if let Some(latency) = latency {
            lines.push(format!(
                "  refinement {stage}: median {} ms, p95 {} ms",
                latency.median_ms, latency.p95_ms
            ));
        }
    }
    lines
}

pub(crate) fn run_activity(rpc: RpcOptions<'_>, args: ActivityArgs) -> Result<i32, CliError> {
    if args.limit == Some(0) {
        return Err(CliError::usage("--limit must be a positive integer"));
    }
    let params = ActivityReportParams {
        since: args.since,
        repo: args.repo,
        limit: args.limit,
        slo: args.slo,
        admission_log: if args.slo {
            admission_log(args.admission_log)?
        } else {
            None
        },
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
        lines.extend(res.slo.iter().flat_map(slo_lines));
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
        .goal
        .with_target(args.target.target)
        .resolve_online(rpc, &args.repo, args.today.as_deref())?
        .into_wire()?;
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
        .goal
        .with_target(args.target.target)
        .resolve_online(rpc, &repo, args.today.as_deref())?
        .into_wire()?;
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
