use std::path::PathBuf;

use clap::Args;
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, ProjectSyncParams, ProjectSyncResult,
    RepoInitAction, RepoInitParams, RepoInitResult, RepoSlug,
};

use crate::{RpcOptions, validate_today_opt};

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Repository slug (`owner/name`).
    #[arg(value_name = "REPO")]
    repo: String,
    /// Optional local checkout path to record on registration.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
    /// Optional default branch name (default: daemon default).
    #[arg(long, value_name = "BRANCH")]
    default_branch: Option<String>,
    /// Repeatable area label slug(s) to create (e.g. `--area core`).
    #[arg(long = "area", value_name = "NAME")]
    areas: Vec<String>,
    /// Preview label creation and registration without writing to GitHub or SQLite.
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_init(rpc: RpcOptions<'_>, args: InitArgs) -> Result<i32, CliError> {
    let checkout_path = args
        .cwd
        .map(|p| {
            let abs = if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .map_err(|e| CliError::runtime(format!("failed to read cwd: {e}")))?
                    .join(p)
            };
            Ok::<_, CliError>(abs.display().to_string())
        })
        .transpose()?;
    let params = RepoInitParams {
        repo: args.repo,
        checkout_path,
        default_branch: args.default_branch,
        areas: args.areas,
        dry_run: args.dry_run,
    };
    let raw = rpc.call_unary("repo.init", &params)?;
    let res: RepoInitResult = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid repo.init response: {e}")))?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "foreman init {}: action={} registered={} labels={}",
            res.repo,
            res.action.as_str(),
            res.registered,
            res.labels.len()
        ))?;
        for label in &res.labels {
            write_stdout_line(&format!("  [{}] {}", label.status.as_str(), label.name))?;
        }
        Ok(())
    })?;
    Ok(if res.action == RepoInitAction::Failed {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

#[derive(Debug, Args)]
pub(crate) struct ProjectSyncArgs {
    /// Repository slug (`owner/name`).
    #[arg(value_name = "REPO")]
    repo: String,
    /// GitHub ProjectV2 number (`<N>` or `<owner>/<N>`).
    #[arg(long, value_name = "N")]
    project: String,
    /// Preview GraphQL board updates without mutating GitHub.
    #[arg(long)]
    dry_run: bool,
    /// Override reference calendar date (`YYYY-MM-DD`).
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,
}

fn parse_project_arg(repo: &str, raw: &str) -> Result<u64, CliError> {
    let slug =
        RepoSlug::parse(repo).map_err(|e| CliError::usage(format!("invalid repository: {e}")))?;
    if let Some((owner, num_str)) = raw.split_once('/') {
        if !owner.eq_ignore_ascii_case(slug.owner()) {
            return Err(CliError::usage(format!(
                "--project owner {owner:?} must match repository owner {:?}",
                slug.owner()
            )));
        }
        return num_str
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| CliError::usage("--project number must be a positive integer"));
    }
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--project must be a positive integer or <owner>/<n>"))
}

pub(crate) fn run_project_sync(
    rpc: RpcOptions<'_>,
    args: ProjectSyncArgs,
) -> Result<i32, CliError> {
    validate_today_opt(args.today.as_deref())?;
    let project = parse_project_arg(&args.repo, &args.project)?;
    let params = ProjectSyncParams {
        repo: args.repo,
        project,
        dry_run: args.dry_run,
        today: args.today,
    };
    let raw = rpc.call_unary("project.sync", &params)?;
    let res: ProjectSyncResult = serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid project.sync response: {e}")))?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "foreman project-sync {} (project #{}, dry_run={}): {} item(s), {} failed",
            res.repo,
            res.project,
            res.dry_run,
            res.entries.len(),
            res.failed_count
        ))?;
        for e in &res.entries {
            let st = e
                .status
                .map(|s| format!(" -> {}", s.display_name()))
                .unwrap_or_default();
            let reason = e
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            write_stdout_line(&format!("  #{}: {}{st}{reason}", e.issue, e.kind.as_str()))?;
        }
        Ok(())
    })?;
    Ok(if res.failed_count > 0 {
        EXIT_USAGE_OR_ERROR
    } else {
        EXIT_OK
    })
}
