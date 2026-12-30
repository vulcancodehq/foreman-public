//! Synchronous, zero-Tokio CLI subcommands for founder-only issue refinement (`refine`)
//! and performance measurement (`measure`).
//!
//! Reads draft, parameter, and observation files locally with bounded regular-file/stdin
//! guards (`<= 1 MiB`) and NEVER passes host file paths to `foremand`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{DirBuilder, File, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clap::{ArgGroup, Args, Subcommand};
use foreman_contract::refine::{leftover_draft, parse_brief_context, validate_draft};
use foreman_contract::sha256::sha256_hex;
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::{
    TrustedFileError, current_euid, open_trusted_dir_chain, read_regular_file_at_nofollow,
    read_regular_file_bounded, read_regular_file_bounded_nofollow,
};
use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, HarnessKind as Host, MeasureAction,
    MeasureClaimParams, MeasureImportParams, MeasureOpenVerificationAction,
    MeasureOpenVerificationParams, MeasureOpenVerificationResult, MeasureRefreshAction,
    MeasureRefreshParams, MeasureRefreshResult, MeasureStage, MeasureTicketParams,
    MeasureTicketResult, RefineAction, RefineApplyParams, RefineBriefAction, RefineBriefContext,
    RefineBriefIssue, RefineBriefParams, RefineBriefPayload, RefineBriefResult,
    RefineChoiceChanges, RefineDisposition, RefineDraftValidation, RefineLabelChanges,
    RefineNextParams, RefineNextResult, RefineRefreshParams, RefineResult, RefineSectionChange,
    is_sha256_hex,
};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, openat};
use nix::sys::stat::{Mode, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use ring::rand::{SystemRandom, generate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::RpcOptions;
use crate::atomic_rename::{RenameMode, rename_at};
use crate::goal_flags::GoalFlags;
use crate::skills;
use crate::tracker::{call_tracker, parse_enum, read_body_file, resolve_optional_basis};
use crate::upgrade::validate_absolute_path;

#[path = "refine_loop.rs"]
mod refine_loop;

const MAX_LOCAL_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Subcommand)]
enum RefineOffline {
    /// Check a draft against its brief context without contacting the daemon.
    ValidateDraft(ValidateDraftArgs),
    /// Edit the draft that the launcher bound, with JSON edits from stdin.
    ///
    /// The launcher sets `FOREMAN_VERIFIER_DRAFT_PATH`, `FOREMAN_VERIFIER_BRIEF_CONTEXT` and
    /// `FOREMAN_VERIFIER_CHECKOUT`. No argument can name a path.
    PatchDraft(PatchDraftArgs),
    /// Bind the verifier of a draft to its brief, or decide whether to continue that verifier.
    VerifierSession(VerifierSessionArgs),
    /// Track the one pending event reader and the candidates of a refinement pass.
    PassState(PassStateArgs),
}

#[derive(Debug, Args)]
struct PassStateArgs {
    #[command(subcommand)]
    command: PassStateCommand,
}

#[derive(Debug, Subcommand)]
enum PassStateCommand {
    /// Record the next event reader before it starts. Refused while another one is pending.
    ArmReader(PassReaderArgs),
    /// Record that the pending event reader ended.
    ConsumeReader(PassReaderArgs),
    /// Reserve candidates before their work starts. One conflict refuses them all.
    Reserve(PassReserveArgs),
    /// End the work on a reserved candidate.
    Complete(PassCompleteArgs),
    /// Start a new pass that keeps active candidates and open written issues.
    RefreshPass(PassRefreshArgs),
}

#[derive(Debug, Args)]
struct PassTarget {
    /// Absolute private state file of this coordinator session.
    #[arg(long, value_name = "PATH")]
    state: PathBuf,

    /// Repository slug (`owner/repo`) that the state file is bound to.
    #[arg(long, value_name = "REPO")]
    repo: String,
}

#[derive(Debug, Args)]
struct PassReaderArgs {
    #[command(flatten)]
    target: PassTarget,

    /// Label or host handle of the reader.
    #[arg(long, value_name = "ID", value_parser = parse_handle)]
    handle: String,

    /// Highest processed event `seq`. It never decreases.
    #[arg(long, value_name = "SEQ")]
    cursor: u64,
}

#[derive(Debug, Args)]
struct PassReserveArgs {
    #[command(flatten)]
    target: PassTarget,

    /// Comma-separated issue numbers to reserve.
    #[arg(long, value_name = "ISSUES")]
    issues: String,
}

#[derive(Debug, Args)]
struct PassCompleteArgs {
    #[command(flatten)]
    target: PassTarget,

    /// Reserved issue whose work ended.
    #[arg(long, value_name = "ISSUE")]
    issue: u64,

    /// The issue received a tracker write.
    #[arg(long)]
    written: bool,
}

#[derive(Debug, Args)]
struct PassRefreshArgs {
    #[command(flatten)]
    target: PassTarget,

    /// Comma-separated written issues that are still open. Every other written issue is dropped.
    #[arg(long, value_name = "ISSUES")]
    open_written: Option<String>,
}

#[derive(Debug, Args)]
struct VerifierSessionArgs {
    #[command(subcommand)]
    command: VerifierSessionCommand,
}

#[derive(Debug, Subcommand)]
enum VerifierSessionCommand {
    /// Record the handles that the host returned for the drafter and the verifier.
    Bind(VerifierSessionBindArgs),
    /// Report `resume` with the bound handle, `fresh` or `refused`.
    Check(VerifierSessionCheckArgs),
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("handles").args(["drafter_handle", "verifier_handle"]).required(true).multiple(true)))]
struct VerifierSessionBindArgs {
    #[command(flatten)]
    target: VerifierSessionTarget,

    /// Handle of an agent that drafted or corrected. Every recorded one stays refused.
    #[arg(long, value_name = "ID", value_parser = parse_handle)]
    drafter_handle: Option<String>,

    /// Handle of the agent that verifies the draft.
    #[arg(long, value_name = "ID", value_parser = parse_handle)]
    verifier_handle: Option<String>,

    /// Drop the bound verifier first. Drafter handles stay recorded.
    #[arg(long)]
    reset: bool,
}

#[derive(Debug, Args)]
struct VerifierSessionCheckArgs {
    #[command(flatten)]
    target: VerifierSessionTarget,

    /// Full SHA of the default-branch commit that the verifier read.
    #[arg(long, value_name = "SHA")]
    main: String,

    /// Refuse unless this is the bound verifier handle.
    #[arg(long, value_name = "ID", value_parser = parse_handle)]
    candidate_handle: Option<String>,
}

#[derive(Debug, Args)]
struct VerifierSessionTarget {
    /// Absolute context file that `--brief-file` reported as `context_path`.
    #[arg(long, value_name = "CONTEXT_JSON")]
    brief: PathBuf,

    /// Host that runs the agents (claude, codex or agy).
    #[arg(long, value_name = "HOST")]
    host: Host,

    /// SHA-256 of the issue body that the draft revises.
    #[arg(long, value_name = "SHA256")]
    expect_revision: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierSession {
    drafter_handles: BTreeSet<String>,
    /// Absent after a brief is published, until the next `bind`.
    #[serde(deserialize_with = "Option::deserialize")]
    binding: Option<VerifierBinding>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierBinding {
    repo: String,
    issue: u64,
    body_revision: String,
    main: String,
    context_sha256: String,
    host: Host,
    #[serde(deserialize_with = "Option::deserialize")]
    verifier_handle: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum VerifierSessionDecision {
    Bound {
        #[serde(skip_serializing_if = "Option::is_none")]
        verifier_handle: Option<String>,
    },
    Resume {
        verifier_handle: String,
    },
    Fresh {
        reason: String,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Args)]
struct PatchDraftArgs {
    /// SHA-256 of the draft before the edits.
    #[arg(long, value_name = "SHA256")]
    expect_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftEdits {
    edits: Vec<DraftEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftEdit {
    old: String,
    new: String,
}

#[derive(Serialize)]
struct DraftPatchResult {
    patched: bool,
    /// Digest of the draft now on disk.
    sha256: String,
    #[serde(flatten)]
    validation: RefineDraftValidation,
}

#[derive(Debug, Args)]
struct ValidateDraftArgs {
    /// Context file that `--brief-file` reported as `context_path`.
    #[arg(long, value_name = "CONTEXT_JSON")]
    brief: String,

    /// Draft file to check (`-` reads stdin).
    #[arg(long, value_name = "FILE_OR_DASH")]
    draft: String,

    /// Absolute Git checkout that holds the brief's commit.
    #[arg(long, value_name = "PATH")]
    checkout: PathBuf,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(crate) struct RefineArgs {
    #[command(subcommand)]
    offline: Option<RefineOffline>,

    /// Repository slug (`owner/repo`).
    #[arg(value_name = "REPO", required = true)]
    repo: Option<String>,

    /// Target issue number (omit when using `--next`).
    #[arg(value_name = "ISSUE")]
    issue: Option<u64>,

    #[command(flatten)]
    mode: RefineModes,

    #[command(flatten)]
    output: RefineOutputArgs,

    /// Comma-separated issue numbers already attempted in this wake (`--next`).
    #[arg(long, value_name = "ISSUES")]
    tried: Option<String>,

    /// Comma-separated tried issues that made a tracker write (`--next`).
    #[arg(long, value_name = "ISSUES")]
    written: Option<String>,

    /// Comma-separated issues whose drafts are still in progress (`--next`).
    #[arg(long, value_name = "ISSUES")]
    in_progress: Option<String>,

    /// Cap this wake's total refinements; omit to use the live free capacity (`--next`).
    #[arg(long, allow_hyphen_values = true, value_name = "N")]
    count: Option<i64>,

    /// Cap returned candidates (`--next`).
    #[arg(long, value_name = "N")]
    limit: Option<usize>,

    /// With `--apply`, validate declared visual scenarios.
    #[arg(long)]
    validate_visual: bool,

    /// With `--apply`, SHA-256 of the draft that passed verification (required unless `--dry-run`).
    #[arg(long, value_name = "SHA256")]
    verified_sha256: Option<String>,

    /// Require the live issue body SHA-256 to match before writing (a live `--apply` needs it).
    #[arg(long, value_name = "SHA256")]
    expect_revision: Option<String>,

    /// Direct founder session authority basis.
    #[arg(long)]
    founder: bool,

    /// Delegated authority action class.
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,

    #[command(flatten)]
    goal: GoalFlags,

    /// Override UTC calendar date (`YYYY-MM-DD`).
    #[arg(long, value_name = "YYYY-MM-DD")]
    today: Option<String>,

    /// Preview changes without writing to GitHub or SQLite.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("refine_mode").args(["next", "apply", "refresh", "force"])))]
struct RefineModes {
    /// Select the next refinement candidates for this wake.
    #[arg(long)]
    next: bool,

    /// Validate and apply a reviewed draft file (`-` reads stdin).
    #[arg(long, value_name = "FILE_OR_DASH")]
    apply: Option<String>,

    /// Update only `lane.base` and `lane.refreshed_at`.
    #[arg(long)]
    refresh: bool,

    /// Bypass non-existence brief refusals when inspecting an open issue.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct RefineOutputArgs {
    /// Write the brief and its sibling assignment files and print their metadata.
    #[arg(long, value_name = "PATH")]
    brief_file: Option<String>,

    /// Render assignments for claude, codex or agy.
    #[arg(long, requires = "brief_file", value_name = "HOST")]
    host: Option<Host>,

    /// Absolute checkout path for subagents (defaults to the registered local checkout).
    #[arg(long, requires = "brief_file", value_name = "PATH")]
    checkout: Option<String>,

    /// Include full before/after sections and, in JSON, full choices from `--apply`.
    #[arg(long)]
    diff: bool,
}

fn parse_csv_positive_issues(raw: Option<&str>, flag: &str) -> Result<Vec<u64>, CliError> {
    let Some(text) = raw else {
        return Ok(Vec::new());
    };
    if text.is_empty() {
        return Err(CliError::usage(format!(
            "{flag} expects comma-separated positive issue numbers"
        )));
    }
    let mut out = Vec::new();
    for part in text.split(',') {
        if part.is_empty() || part.starts_with('0') {
            return Err(CliError::usage(format!(
                "{flag} expects comma-separated positive issue numbers, got {part:?}"
            )));
        }
        let n = part.parse::<u64>().ok().filter(|&v| v > 0).ok_or_else(|| {
            CliError::usage(format!(
                "{flag} expects comma-separated positive issue numbers, got {part:?}"
            ))
        })?;
        out.push(n);
    }
    Ok(out)
}

fn read_draft_input(spec: &str) -> Result<Result<String, String>, CliError> {
    if spec == "-" {
        return read_body_file("-", "--apply").map(Ok);
    }
    let path = Path::new(spec);
    match read_regular_file_bounded(path, MAX_LOCAL_FILE_BYTES) {
        Ok(buf) => String::from_utf8(buf)
            .map(Ok)
            .map_err(|_| CliError::usage(format!("--apply {} is not valid UTF-8", path.display()))),
        Err(TrustedFileError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Ok(Err(format!("draft file is missing: {spec}")))
        }
        Err(
            err @ (TrustedFileError::InvalidSize { .. }
            | TrustedFileError::NotRegularFile { .. }
            | TrustedFileError::UnsafePath { .. }),
        ) => Err(CliError::usage(format!("--apply: {err}"))),
        Err(other) => Err(CliError::runtime(format!(
            "failed to read --apply: {other}"
        ))),
    }
}

fn render_refine_messages(output: &RefineResult) -> Result<(), CliError> {
    let dry = if output.dry_run { " (dry run)" } else { "" };
    write_stdout_line(&format!(
        "#{}: {}{dry}",
        output.issue,
        output.action.as_str()
    ))?;
    for reason in output.reasons.iter().chain(output.findings.iter()) {
        write_stdout_line(&format!("- {reason}"))?;
    }
    if output.action == RefineAction::Current {
        return Ok(());
    }
    if let Some(ref at) = output.refreshed_at {
        write_stdout_line(&format!("base: {}; refreshed_at: {at}", output.base))?;
    }
    if !output.cleared.is_empty() {
        write_stdout_line(&format!("cleared: {}", output.cleared.join("; ")))?;
    }
    for dropped in &output.dropped {
        if dropped == "Decisions" {
            write_stdout_line(
                "dropped: ## Decisions heading (its ### Decision subsections are appended to ## Choices made)",
            )?;
        } else if let Some(rest) = dropped.strip_prefix("Decision: ") {
            write_stdout_line(&format!("dropped: ### {rest} (already on the issue)"))?;
        } else if dropped == "Open questions" {
            write_stdout_line("dropped: ## Open questions (None.; not written)")?;
        }
    }
    for notice in &output.founder_notices {
        write_stdout_line(&format!("founder_notice: {}", notice.message))?;
    }
    for warning in &output.warnings {
        write_stdout_line(&format!("warning: {warning}"))?;
    }
    Ok(())
}

fn render_refine_refresh_human(output: &RefineResult) -> Result<(), CliError> {
    render_refine_messages(output)?;
    if output.action == RefineAction::Current {
        return Ok(());
    }
    render_refine_changes(output)?;
    if !output.labels.add.is_empty() {
        write_stdout_line(&format!(
            "labels: -{} +{}",
            output.labels.remove.join(", "),
            output.labels.add.join(", ")
        ))?;
    }
    Ok(())
}

fn emit_apply_result(
    json_mode: bool,
    mut output: RefineResult,
    diff: bool,
) -> Result<i32, CliError> {
    let exit_code = refine_exit_code(output.action);
    if json_mode && !diff {
        let changes = std::mem::take(&mut output.changes);
        let choices = RefineChoiceSummary::from(&std::mem::take(&mut output.choices));
        let mut compact = serde_json::to_value(output)
            .map_err(|err| CliError::runtime(format!("failed to serialize JSON output: {err}")))?;
        compact["changes"] = json!(summarize_refine_changes(&changes).collect::<Vec<_>>());
        compact["choices"] = json!(choices);
        emit_result(true, &compact, || Ok(()))?;
    } else {
        if json_mode {
            output.decisions = None;
        }
        emit_result(json_mode, &output, || {
            render_refine_apply_human(&output, diff)
        })?;
    }
    Ok(exit_code)
}

fn render_refine_apply_human(output: &RefineResult, diff: bool) -> Result<(), CliError> {
    render_refine_messages(output)?;
    if let Some(revision) = output
        .revision_after
        .as_ref()
        .or(output.revision_before.as_ref())
    {
        write_stdout_line(&format!("revision: {revision}"))?;
    }
    write_stdout_line(&format!(
        "choices: {} kept, {} new, {} removed",
        output.choices.kept.len(),
        output.choices.added.len(),
        output.choices.dropped.len(),
    ))?;
    if !diff && let Some(decisions) = &output.decisions {
        write_stdout_line(&format!(
            "decisions: {} kept, {} new",
            decisions.kept, decisions.added,
        ))?;
    }
    write_stdout_line(&format!(
        "labels: {} added, {} removed",
        output.labels.add.len(),
        output.labels.remove.len(),
    ))?;
    if diff {
        render_refine_changes(output)?;
    } else if output.dry_run {
        for change in summarize_refine_changes(&output.changes) {
            write_stdout_line(&format!(
                "{} (+{}, -{})",
                change.section, change.added_lines, change.removed_lines
            ))?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct RefineChangeSummary<'a> {
    section: &'a str,
    added_lines: usize,
    removed_lines: usize,
}

#[derive(Serialize)]
struct RefineChoiceSummary {
    kept: usize,
    added: usize,
    dropped: usize,
}

impl From<&RefineChoiceChanges> for RefineChoiceSummary {
    fn from(choices: &RefineChoiceChanges) -> Self {
        Self {
            kept: choices.kept.len(),
            added: choices.added.len(),
            dropped: choices.dropped.len(),
        }
    }
}

fn summarize_refine_changes(
    changes: &[RefineSectionChange],
) -> impl Iterator<Item = RefineChangeSummary<'_>> {
    changes.iter().map(|change| RefineChangeSummary {
        section: &change.section,
        added_lines: refine_diff_lines(&change.after).count(),
        removed_lines: refine_diff_lines(&change.before).count(),
    })
}

fn refine_diff_lines(body: &str) -> impl Iterator<Item = &str> {
    body.split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
}

fn render_refine_changes(output: &RefineResult) -> Result<(), CliError> {
    for change in &output.changes {
        let first = change
            .after
            .trim_start_matches(['\r', '\n'])
            .split('\n')
            .next()
            .unwrap_or("")
            .trim_end_matches('\r');
        if first != format!("## {}", change.section) {
            write_stdout_line(&format!("## {}", change.section))?;
        }
        for line in refine_diff_lines(&change.before) {
            write_stdout_line(&format!("- {line}"))?;
        }
        for line in refine_diff_lines(&change.after) {
            write_stdout_line(&format!("+ {line}"))?;
        }
    }
    Ok(())
}

fn refine_exit_code(action: RefineAction) -> i32 {
    match action {
        RefineAction::Applied
        | RefineAction::Refreshed
        | RefineAction::DesignDeclared
        | RefineAction::Current => EXIT_OK,
        RefineAction::Refused => EXIT_FINDINGS,
        RefineAction::Partial | RefineAction::Failed => EXIT_USAGE_OR_ERROR,
    }
}

pub(crate) fn run_refine(rpc: RpcOptions<'_>, mut args: RefineArgs) -> Result<i32, CliError> {
    match args.offline {
        Some(RefineOffline::ValidateDraft(args)) => return run_validate_draft(rpc.json, &args),
        Some(RefineOffline::PatchDraft(args)) => return run_patch_draft(rpc.json, &args),
        Some(RefineOffline::VerifierSession(args)) => {
            return run_verifier_session(rpc.json, args.command);
        }
        Some(RefineOffline::PassState(args)) => {
            return refine_loop::run_pass_state(rpc.json, args.command);
        }
        None => {}
    }
    let repo = args.repo.take().unwrap_or_default();
    validate_refine_flags(&args)?;
    let goal = std::mem::take(&mut args.goal)
        .resolve_online(rpc, &repo, args.today.as_deref())?
        .into_wire()?;

    if args.mode.next {
        return run_refine_next(rpc, repo, args, goal);
    }

    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("refine requires --next or a positive <ISSUE> number"))?;

    if let Some(spec) = args.mode.apply.take() {
        return run_refine_apply(rpc, (repo, issue), args, spec, goal);
    }

    if args.mode.refresh {
        let params = RefineRefreshParams {
            repo,
            issue,
            expect_revision: args.expect_revision,
            dry_run: args.dry_run,
            goal,
            today: args.today,
        };
        let res: RefineResult = call_tracker(rpc, "refine.refresh", &params)?;
        emit_result(rpc.json, &res, || render_refine_refresh_human(&res))?;
        return Ok(refine_exit_code(res.action));
    }

    run_refine_brief(rpc, (repo, issue), args, goal)
}

fn run_validate_draft(json_mode: bool, args: &ValidateDraftArgs) -> Result<i32, CliError> {
    validate_absolute_path("--checkout", &args.checkout)?;
    require_git_checkout(&args.checkout)?;
    let context = read_context(Path::new(&args.brief))?
        .ok_or_else(|| CliError::usage(format!("--brief {} is missing", args.brief)))?;
    let draft = read_body_file(&args.draft, "--draft")?;
    let result = validate_draft(&context, &draft, |paths| {
        pinned_tree(&args.checkout, &context.main, paths)
    })
    .map_err(|err| CliError::usage(format!("--brief {}: {err}", args.brief)))?;
    emit_result(json_mode, &result, || render_draft_validation(&result))?;
    Ok(if result.valid { EXIT_OK } else { EXIT_FINDINGS })
}

fn render_draft_validation(result: &RefineDraftValidation) -> Result<(), CliError> {
    let verdict = if result.valid { "valid" } else { "invalid" };
    write_stdout_line(&format!("#{}: {verdict}", result.issue))?;
    for (mark, lines) in [
        ("- ", &result.findings),
        ("warning: ", &result.warnings),
        ("deferred: ", &result.deferred_checks),
    ] {
        for line in lines {
            write_stdout_line(&format!("{mark}{line}"))?;
        }
    }
    Ok(())
}

fn bound_path(variable: &str) -> Result<PathBuf, CliError> {
    let path = std::env::var_os(variable)
        .ok_or_else(|| CliError::usage(format!("{variable} is not set by the launcher")))?;
    validate_absolute_path(variable, Path::new(&path))
}

fn run_patch_draft(json_mode: bool, args: &PatchDraftArgs) -> Result<i32, CliError> {
    if !is_sha256_hex(&args.expect_sha256) {
        return Err(CliError::usage(
            "--expect-sha256 expects 64 lowercase hex digits",
        ));
    }
    let draft_path = bound_path("FOREMAN_VERIFIER_DRAFT_PATH")?;
    let context_path = bound_path("FOREMAN_VERIFIER_BRIEF_CONTEXT")?;
    let checkout = bound_path("FOREMAN_VERIFIER_CHECKOUT")?;
    if context_path != context_path_for(&draft_path) {
        return Err(CliError::usage(
            "FOREMAN_VERIFIER_BRIEF_CONTEXT is not the context beside the bound draft",
        ));
    }
    let (Some(parent), Some(leaf), Some(context_leaf)) = (
        draft_path.parent(),
        draft_path.file_name().and_then(OsStr::to_str),
        context_path.file_name().and_then(OsStr::to_str),
    ) else {
        return Err(CliError::usage(
            "FOREMAN_VERIFIER_DRAFT_PATH does not name a file",
        ));
    };
    require_git_checkout(&checkout)?;
    let edits: DraftEdits = serde_json::from_str(&read_body_file("-", "patch-draft")?)
        .map_err(|err| CliError::usage(format!("invalid edits on stdin: {err}")))?;

    let refused = |err: &dyn std::fmt::Display| {
        CliError::usage(format!("cannot patch {}: {err}", draft_path.display()))
    };
    let dir = lock_trusted_dir(parent).map_err(|err| refused(&err))?;
    let read = |leaf, path| {
        read_regular_file_at_nofollow(&dir, leaf, path, MAX_LOCAL_FILE_BYTES)
            .map_err(|err| refused(&err))
    };
    let original = read(leaf, &draft_path)?;
    let context = parse_brief_context(&read(context_leaf, &context_path)?)
        .map_err(|err| refused(&format!("invalid context: {err}")))?;
    let found = sha256_hex(&original);
    if found != args.expect_sha256 {
        return Err(refused(&format!("its SHA-256 is {found}")));
    }
    let original = String::from_utf8(original).map_err(|err| refused(&err))?;
    let patched = edit_draft(original, &edits.edits).map_err(|err| refused(&err))?;
    let edited = sha256_hex(patched.as_bytes());
    if edited == found {
        return Err(refused(&"the edits change nothing"));
    }
    let validation = validate_draft(&context, &patched, |paths| {
        pinned_tree(&checkout, &context.main, paths)
    })
    .map_err(|err| refused(&err))?;
    let result = DraftPatchResult {
        patched: validation.valid,
        sha256: if validation.valid {
            publish_files(dir.as_fd(), [(leaf, &patched)]).map_err(|err| {
                let draft = draft_path.display();
                CliError::runtime(format!("cannot publish {draft}: {err}"))
            })?;
            edited
        } else {
            found
        },
        validation,
    };
    emit_draft_patch(json_mode, &result)
}

/// Reports what is on disk even when stdout fails, because the draft may already have changed.
fn emit_draft_patch(json_mode: bool, result: &DraftPatchResult) -> Result<i32, CliError> {
    emit_result(json_mode, result, || {
        write_stdout_line(&format!("patched: {}", result.patched))?;
        write_stdout_line(&format!("sha256: {}", result.sha256))?;
        render_draft_validation(&result.validation)
    })
    .map_err(|err| {
        let reason = match err {
            CliError::BrokenPipe => "broken pipe".to_owned(),
            CliError::Usage(message) | CliError::Runtime { message, .. } => message,
        };
        let state = if result.patched {
            "was changed"
        } else {
            "is unchanged"
        };
        CliError::runtime(format!(
            "cannot write the receipt: {reason}; the draft {state}, with SHA-256 {}",
            result.sha256
        ))
    })?;
    Ok(if result.patched {
        EXIT_OK
    } else {
        EXIT_FINDINGS
    })
}

fn parse_handle(value: &str) -> Result<String, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("expected printable ASCII without spaces".to_owned());
    }
    Ok(value.to_owned())
}

fn run_verifier_session(json_mode: bool, command: VerifierSessionCommand) -> Result<i32, CliError> {
    let target = match &command {
        VerifierSessionCommand::Bind(args) => &args.target,
        VerifierSessionCommand::Check(args) => &args.target,
    };
    let brief = validate_absolute_path("--brief", &target.brief)?;
    let refused = |err: &dyn std::fmt::Display| {
        CliError::usage(format!("--brief {}: {err}", brief.display()))
    };
    let (Some(parent), Some(leaf)) = (brief.parent(), brief.file_name().and_then(OsStr::to_str))
    else {
        return Err(refused(&"does not name a file"));
    };
    let session_leaf =
        verifier_session_leaf(leaf).ok_or_else(|| refused(&"expected a .ctx.json file"))?;

    let dir = lock_trusted_dir(parent).map_err(|err| refused(&err))?;
    let bytes = read_regular_file_at_nofollow(&dir, leaf, &brief, MAX_LOCAL_FILE_BYTES)
        .map_err(|err| refused(&err))?;
    let context =
        parse_brief_context(&bytes).map_err(|err| refused(&format!("invalid context: {err}")))?;
    let session = read_verifier_session(dir.as_fd(), &session_leaf)?;
    let refuse = |reason| VerifierSessionDecision::Refused { reason };
    let mut current = VerifierBinding {
        repo: context.repo,
        issue: context.issue,
        body_revision: context.body_revision,
        main: context.main,
        context_sha256: sha256_hex(&bytes),
        host: target.host,
        verifier_handle: None,
    };

    let decision = if target.expect_revision != current.body_revision {
        refuse("--expect-revision does not match the brief".to_owned())
    } else {
        match command {
            VerifierSessionCommand::Bind(args) => {
                current.verifier_handle = args.verifier_handle;
                match bind_verifier_session(session, current, args.drafter_handle, args.reset) {
                    Ok(session) => {
                        publish_private_state(dir.as_fd(), &session_leaf, &session)?;
                        VerifierSessionDecision::Bound {
                            verifier_handle: session
                                .binding
                                .and_then(|bound| bound.verifier_handle),
                        }
                    }
                    Err(reason) => refuse(reason),
                }
            }
            VerifierSessionCommand::Check(args) if args.main != current.main => {
                refuse("--main does not match the brief".to_owned())
            }
            VerifierSessionCommand::Check(args) => {
                check_verifier_session(session, &current, args.candidate_handle.as_deref())
            }
        }
    };
    emit_verifier_session(json_mode, &decision)
}

fn verifier_session_leaf(context_leaf: &str) -> Option<String> {
    let stem = context_leaf.strip_suffix(".ctx.json")?;
    (!stem.is_empty()).then(|| format!("{stem}.verifier-session.json"))
}

/// Reads a regular `0600` file of this user in the locked `dir`. Only absence gives `None`.
fn read_private_state(dir: BorrowedFd<'_>, leaf: &str) -> Result<Option<Vec<u8>>, CliError> {
    let unusable = |err: io::Error| CliError::usage(format!("cannot read {leaf}: {err}"));
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(dir, leaf, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) => return Ok(None),
        Err(err) => return Err(unusable(err.into())),
    };
    let meta = file.metadata().map_err(unusable)?;
    if !meta.is_file() || meta.uid() != current_euid() || meta.mode() & 0o7777 != 0o600 {
        let expected = "expected a regular file of this user with mode 0600";
        return Err(unusable(io::Error::other(expected)));
    }
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(unusable)?;
    if bytes.len() > MAX_LOCAL_FILE_BYTES {
        return Err(unusable(ErrorKind::FileTooLarge.into()));
    }
    Ok(Some(bytes))
}

/// Refuses a state that [`read_private_state`] could not read back.
fn publish_private_state(
    dir: BorrowedFd<'_>,
    leaf: &str,
    state: &impl Serialize,
) -> Result<(), CliError> {
    let text = json!(state).to_string();
    if text.len() > MAX_LOCAL_FILE_BYTES {
        return Err(CliError::usage(format!(
            "{leaf} would exceed {MAX_LOCAL_FILE_BYTES} bytes"
        )));
    }
    publish_files(dir, [(leaf, &text)])
        .map_err(|err| CliError::runtime(format!("cannot publish {leaf}: {err}")))
}

fn read_verifier_session(
    dir: BorrowedFd<'_>,
    leaf: &str,
) -> Result<Option<VerifierSession>, CliError> {
    let Some(bytes) = read_private_state(dir, leaf)? else {
        return Ok(None);
    };
    let invalid = |err: &dyn std::fmt::Display| {
        CliError::usage(format!("{leaf} is not a verifier session: {err}"))
    };
    let session: VerifierSession = serde_json::from_slice(&bytes).map_err(|err| invalid(&err))?;
    for handle in session
        .drafter_handles
        .iter()
        .chain(session.verifier_handle())
    {
        parse_handle(handle).map_err(|err| invalid(&err))?;
    }
    if session.verifier_is_drafter() {
        return Err(invalid(&"the verifier is a drafter"));
    }
    Ok(Some(session))
}

impl VerifierSession {
    fn verifier_handle(&self) -> Option<&String> {
        self.binding.as_ref()?.verifier_handle.as_ref()
    }

    fn verifier_is_drafter(&self) -> bool {
        self.verifier_handle()
            .is_some_and(|handle| self.drafter_handles.contains(handle))
    }
}

impl VerifierBinding {
    fn changed_field(&self, current: &Self) -> Option<&'static str> {
        [
            ("repo", self.repo == current.repo),
            ("issue", self.issue == current.issue),
            ("body_revision", self.body_revision == current.body_revision),
            ("main", self.main == current.main),
            ("host", self.host == current.host),
        ]
        .into_iter()
        .find_map(|(field, same)| (!same).then_some(field))
    }
}

/// Binds `current` and keeps every recorded drafter. `reset` drops the bound verifier and host.
fn bind_verifier_session(
    recorded: Option<VerifierSession>,
    mut current: VerifierBinding,
    drafter: Option<String>,
    reset: bool,
) -> Result<VerifierSession, String> {
    let mut session = recorded.unwrap_or_default();
    session.drafter_handles.extend(drafter);
    if let Some(bound) = session.binding.take()
        && bound.context_sha256 == current.context_sha256
    {
        if let Some(field) = bound.changed_field(&current)
            && !(reset && field == "host")
        {
            return Err(format!("{field} differs from the recorded binding"));
        }
        if let Some(handle) = bound.verifier_handle
            && !reset
            && *current
                .verifier_handle
                .get_or_insert_with(|| handle.clone())
                != handle
        {
            return Err("another verifier is already bound".to_owned());
        }
    }
    session.binding = Some(current);
    if session.verifier_is_drafter() {
        return Err("the verifier handle is a drafter handle".to_owned());
    }
    Ok(session)
}

fn check_verifier_session(
    session: Option<VerifierSession>,
    current: &VerifierBinding,
    candidate: Option<&str>,
) -> VerifierSessionDecision {
    let refused = |reason: String| VerifierSessionDecision::Refused { reason };
    let session = session.unwrap_or_default();
    if let Some(field) = session
        .binding
        .as_ref()
        .and_then(|bound| bound.changed_field(current))
    {
        return refused(format!("{field} differs from the recorded binding"));
    }
    if candidate.is_some_and(|handle| session.drafter_handles.contains(handle)) {
        return refused("the candidate handle is a drafter handle".to_owned());
    }
    let Some(verifier_handle) = session
        .binding
        .filter(|bound| bound.context_sha256 == current.context_sha256)
        .and_then(|bound| bound.verifier_handle)
    else {
        return VerifierSessionDecision::Fresh {
            reason: "no verifier is bound to this brief; start a fresh verifier".to_owned(),
        };
    };
    if candidate.is_some_and(|handle| handle != verifier_handle) {
        return refused("the candidate handle is not the bound verifier".to_owned());
    }
    VerifierSessionDecision::Resume { verifier_handle }
}

fn emit_verifier_session(
    json_mode: bool,
    decision: &VerifierSessionDecision,
) -> Result<i32, CliError> {
    let result = json!(decision);
    emit_result(json_mode, &result, || {
        for (field, value) in result.as_object().into_iter().flatten() {
            let text = value.as_str().unwrap_or_default();
            write_stdout_line(&format!("{field}: {text}"))?;
        }
        Ok(())
    })?;
    Ok(match decision {
        VerifierSessionDecision::Refused { .. } => EXIT_FINDINGS,
        _ => EXIT_OK,
    })
}

/// Applies `edits` in order. Each `old` must occur exactly once in the text it edits.
fn edit_draft(mut text: String, edits: &[DraftEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("no edits".to_owned());
    }
    for (index, DraftEdit { old, new }) in edits.iter().enumerate() {
        let at = text
            .find(old.as_str())
            .filter(|&at| !old.is_empty() && text.rfind(old.as_str()) == Some(at))
            .ok_or_else(|| format!("edits[{index}].old must occur exactly once"))?;
        text.replace_range(at..at + old.len(), new);
        if text.len() > MAX_LOCAL_FILE_BYTES {
            return Err(format!(
                "the draft would exceed {MAX_LOCAL_FILE_BYTES} bytes"
            ));
        }
    }
    Ok(text)
}

/// Reads the context at `path` without following a symlink. Only an absent entry gives `None`.
fn read_context(path: &Path) -> Result<Option<RefineBriefContext>, CliError> {
    let Some(bytes) = read_if_present(path)? else {
        return Ok(None);
    };
    parse_brief_context(&bytes).map(Some).map_err(|err| {
        let path = path.display();
        CliError::usage(format!("{path} is not a brief context: {err}"))
    })
}

fn run_git(checkout: &Path, args: &[&str], paths: &BTreeSet<String>) -> io::Result<Output> {
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            git.env_remove(key);
        }
    }
    git.env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(checkout)
        .args(["--literal-pathspecs", "--no-replace-objects"])
        .args(args)
        .args(paths)
        .output()
}

/// Refuses a directory that is not the top of a Git work tree, even inside another one.
fn require_git_checkout(checkout: &Path) -> Result<(), CliError> {
    if !checkout.is_dir() {
        return Err(CliError::usage("--checkout is not a directory"));
    }
    let args = ["rev-parse", "--is-inside-work-tree", "--show-cdup"];
    let output = run_git(checkout, &args, &BTreeSet::new())
        .map_err(|err| CliError::runtime(format!("cannot run git: {err}")))?;
    if output.status.success() && output.stdout.trim_ascii() == b"true" {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = detail.trim();
    Err(CliError::usage(format!(
        "--checkout is not the top of a Git work tree {detail}"
    )))
}

/// Maps each of `paths` that Git records at `commit` to whether it is a directory or submodule.
fn pinned_tree(
    checkout: &Path,
    commit: &str,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, bool>, String> {
    let args = ["ls-tree", "-t", "-z", "--full-tree", commit, "--"];
    let output = run_git(checkout, &args, paths).map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let entries = listing.split('\0').filter_map(|row| row.split_once('\t'));
    Ok(entries
        .filter(|(_, path)| paths.contains(*path))
        .map(|(meta, path)| {
            let is_dir = meta.starts_with("040000 ") || meta.starts_with("160000 ");
            (path.to_owned(), is_dir)
        })
        .collect())
}

/// The context sits beside the draft, so `--apply` finds it without a flag.
fn context_path_for(draft: &Path) -> PathBuf {
    draft.with_extension("ctx.json")
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, CliError> {
    match read_regular_file_bounded_nofollow(path, MAX_LOCAL_FILE_BYTES) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(TrustedFileError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Ok(None)
        }
        Err(err) => Err(CliError::runtime(err.to_string())),
    }
}

/// Records the attempt beside its draft, with the digest of any draft an earlier attempt left.
/// First unbinds the verifier of that attempt, even when the context stays the same.
fn write_brief_context(
    result: &RefineBriefResult,
    brief: &RefineBriefPayload,
) -> Result<PathBuf, CliError> {
    let mut context = result
        .context
        .clone()
        .ok_or_else(|| CliError::runtime("daemon refine.brief response missing `context`"))?;
    let write_error = |err: io::Error| {
        let draft = &brief.draft_path;
        CliError::runtime(format!("cannot write the context of {draft}: {err}"))
    };
    let draft = std::path::absolute(&brief.draft_path).map_err(write_error)?;
    context.initial_draft_sha256 = read_if_present(&draft)?.map(|bytes| sha256_hex(&bytes));
    let text = serde_json::to_string(&context).map_err(|err| write_error(err.into()))?;
    parse_brief_context(text.as_bytes()).map_err(|err| write_error(io::Error::other(err)))?;
    let path = context_path_for(&draft);
    let parent = path.parent().unwrap_or(&path);
    let leaf = path.file_name().unwrap_or_default().to_string_lossy();
    let mut private_dir = DirBuilder::new();
    let created = private_dir.recursive(true).mode(0o700).create(parent);
    let dir = created
        .and_then(|()| lock_trusted_dir(parent))
        .map_err(write_error)?;
    if let Some(session_leaf) = verifier_session_leaf(&leaf)
        && let Some(mut session) = read_verifier_session(dir.as_fd(), &session_leaf)?
    {
        session.binding = None;
        publish_private_state(dir.as_fd(), &session_leaf, &session)?;
    }
    publish_files(dir.as_fd(), [(&leaf, &text)]).map_err(write_error)?;
    Ok(path)
}

/// Says why the draft at `path` does not belong to this apply, from the context beside it.
fn misplaced_draft(
    path: &Path,
    draft: &str,
    repo: &str,
    issue: u64,
) -> Result<Option<String>, CliError> {
    let real = path.canonicalize();
    for path in real.iter().map(PathBuf::as_path).chain([path]) {
        let Some(context) = read_context(&context_path_for(path))? else {
            continue;
        };
        if context.issue != issue || !context.repo.eq_ignore_ascii_case(repo) {
            return Ok(Some(format!(
                "draft-mismatch: the draft belongs to {}#{}, not {repo}#{issue}",
                context.repo, context.issue
            )));
        }
        if let Some(leftover) = leftover_draft(&context, draft) {
            return Ok(Some(leftover));
        }
    }
    Ok(None)
}

fn run_refine_brief(
    rpc: RpcOptions<'_>,
    (repo, issue): (String, u64),
    args: RefineArgs,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let params = RefineBriefParams {
        repo,
        issue,
        goal,
        force: args.mode.force,
        today: args.today,
        open_pr: None,
    };
    let res: RefineBriefResult = call_tracker(rpc, "refine.brief", &params)?;
    match res.action {
        RefineBriefAction::Refused => {
            let refused_json = json!({
                "issue": res.issue,
                "action": "refused",
                "reasons": res.reasons,
            });
            emit_result(rpc.json, &refused_json, || {
                write_stdout_line(&format!("#{}: refused", res.issue))?;
                for r in &res.reasons {
                    write_stdout_line(r)?;
                }
                Ok(())
            })?;
            Ok(EXIT_FINDINGS)
        }
        RefineBriefAction::Brief => {
            let brief = res
                .brief
                .as_ref()
                .ok_or_else(|| CliError::runtime("daemon refine.brief response missing `brief`"))?;
            if let Some(path) = args.output.brief_file.as_deref() {
                emit_brief_file(rpc.json, path, &args.output, &res, brief)?;
            } else {
                let text = res.rendered.as_deref().unwrap_or(&brief.instructions);
                emit_result(rpc.json, brief, || write_stdout_line(text))?;
            }
            Ok(EXIT_OK)
        }
    }
}

#[derive(Serialize)]
struct BriefFileResult<'a> {
    version: u32,
    repo: &'a str,
    issue: &'a RefineBriefIssue,
    action: RefineBriefAction,
    draft_path: &'a str,
    brief_path: &'a str,
    context_path: &'a Path,
    drafter_assignment_path: PathBuf,
    verifier_assignment_path: PathBuf,
    correction_assignment_path: PathBuf,
    main: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a str>,
    reasons: &'a [String],
    truncated: bool,
    validate_visual: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    visual_qa: Option<&'a Value>,
}

fn emit_brief_file(
    json_mode: bool,
    path: &str,
    args: &RefineOutputArgs,
    result: &RefineBriefResult,
    brief: &RefineBriefPayload,
) -> Result<(), CliError> {
    let text = result.rendered.as_deref().unwrap_or(&brief.instructions);
    let [
        context_path,
        drafter_assignment_path,
        verifier_assignment_path,
        correction_assignment_path,
    ] = write_brief_with_assignments(path, args, result, (brief, text))?;
    let base = brief.lane.as_ref().and_then(|lane| lane["base"].as_str());
    let output = BriefFileResult {
        version: brief.version,
        repo: &brief.repo,
        issue: &brief.issue,
        action: result.action,
        draft_path: &brief.draft_path,
        brief_path: path,
        context_path: &context_path,
        drafter_assignment_path,
        verifier_assignment_path,
        correction_assignment_path,
        main: &brief.main,
        base,
        reasons: &result.reasons,
        truncated: brief.truncated,
        validate_visual: brief.visual_qa.is_some(),
        visual_qa: brief.visual_qa.as_ref(),
    };
    emit_result(json_mode, &output, || {
        write_stdout_line(&format!("brief_path: {path}"))?;
        write_stdout_line(&format!("draft_path: {}", output.draft_path))?;
        for (field, path) in [
            ("context_path", &context_path),
            ("drafter_assignment_path", &output.drafter_assignment_path),
            ("verifier_assignment_path", &output.verifier_assignment_path),
            (
                "correction_assignment_path",
                &output.correction_assignment_path,
            ),
        ] {
            write_stdout_line(&format!("{field}: {}", path.display()))?;
        }
        write_stdout_line(&format!("main: {}", output.main))?;
        if let Some(base) = base {
            write_stdout_line(&format!("base: {base}"))?;
        }
        Ok(())
    })
}

fn write_brief_with_assignments(
    path: &str,
    args: &RefineOutputArgs,
    result: &RefineBriefResult,
    (brief, text): (&RefineBriefPayload, &str),
) -> Result<[PathBuf; 4], CliError> {
    let templates = result
        .assignments
        .as_ref()
        .ok_or_else(|| CliError::runtime("daemon refine.brief response missing `assignments`"))?;
    let checkout = args
        .checkout
        .as_deref()
        .or(result.checkout_path.as_deref())
        .ok_or_else(|| {
            CliError::usage("--brief-file requires --checkout or a registered local checkout")
        })?;
    let checklist = verifier_checklist(args.host)?;
    let brief_path = Path::new(path);
    let write_error = |e| CliError::runtime(format!("cannot write --brief-file {path}: {e}"));
    let absolute_brief = std::path::absolute(brief_path).map_err(write_error)?;
    let context_path = write_brief_context(result, brief)?;
    let render = |template: &str| {
        let rendered = skills::markdown(template, args.host).map_err(CliError::runtime)?;
        Ok::<_, CliError>(
            rendered
                .replace("{{checklist_path}}", &checklist)
                .replace("{{checkout}}", checkout)
                .replace("{{context_path}}", &context_path.to_string_lossy())
                .replace("{{brief_path}}", &absolute_brief.to_string_lossy()),
        )
    };
    let leaf = brief_path
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|leaf| path.ends_with(leaf))
        .ok_or_else(|| write_error(io::Error::other("expected a file name")))?;
    let stem = leaf
        .strip_suffix(".md")
        .filter(|s| !s.is_empty())
        .unwrap_or(leaf);
    let drafter_file = format!("{stem}.drafter.md");
    let verifier_file = format!("{stem}.verifier.md");
    let correction_file = format!("{stem}.correction.md");
    let parent = brief_path.parent().unwrap_or_else(|| Path::new("."));
    write_brief_file(
        parent,
        [
            (&drafter_file, &render(&templates.drafter)?),
            (&verifier_file, &render(&templates.verifier)?),
            (&correction_file, &render(&templates.correction)?),
            (leaf, text),
        ],
    )
    .map_err(write_error)?;
    let [drafter, verifier, correction] =
        [drafter_file, verifier_file, correction_file].map(|leaf| brief_path.with_file_name(leaf));
    Ok([context_path, drafter, verifier, correction])
}

fn verifier_checklist(host: Option<Host>) -> Result<String, CliError> {
    let relative_path = |host| {
        Path::new(skills::host_dir(host))
            .join("foreman-coordinator/references/draft-verification.md")
    };
    let Some(host) = host else {
        return Ok(Host::ALL
            .iter()
            .map(|&host| format!("`~/{}`", relative_path(host).display()))
            .collect::<Vec<_>>()
            .join(", "));
    };
    let home = std::env::var("HOME")
        .ok()
        .filter(|home| Path::new(home).is_absolute())
        .ok_or_else(|| {
            CliError::runtime("--host requires an absolute HOME for the verification checklist")
        })?;
    Ok(format!(
        "`{}`",
        Path::new(&home).join(relative_path(host)).display()
    ))
}

fn write_brief_file<const N: usize>(parent: &Path, files: [(&str, &str); N]) -> io::Result<()> {
    publish_files(lock_trusted_dir(parent)?.as_fd(), files)
}

fn lock_trusted_dir(path: &Path) -> io::Result<Flock<OwnedFd>> {
    let dir = open_trusted_dir_chain(path, Some(current_euid())).map_err(io::Error::other)?;
    Flock::lock(dir, FlockArg::LockExclusive).map_err(|(_, err)| err.into())
}

/// Replaces `files` in `dir`, which the caller has locked. A failure restores every file.
fn publish_files<const N: usize>(dir: BorrowedFd<'_>, files: [(&str, &str); N]) -> io::Result<()> {
    let destinations = files
        .into_iter()
        .map(|(leaf, text)| {
            let mode = match fstatat(dir, leaf, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFREG => RenameMode::Exchange,
                Err(Errno::ENOENT) => RenameMode::Exclusive,
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{leaf}: destination must be a regular file"
                    )));
                }
                Err(err) => return Err(err.into()),
            };
            Ok((leaf, text, mode))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let nonce = generate::<[u8; 16]>(&SystemRandom::new())
        .map_err(|_| io::Error::other("failed to generate temporary file name"))?;
    let nonce = u128::from_ne_bytes(nonce.expose());
    let mut staged = Vec::with_capacity(files.len());
    let mut published = 0;
    let result = (|| {
        for (index, (leaf, text, mode)) in destinations.into_iter().enumerate() {
            let staging = format!(".foreman-brief-{nonce:032x}-{index}");
            let fd = openat(
                dir,
                staging.as_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )?;
            staged.push((staging, leaf, mode));
            let mut file = File::from(fd);
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        for (staging, leaf, mode) in &staged {
            rename_at(dir, OsStr::new(staging), dir, OsStr::new(leaf), *mode)?;
            published += 1;
        }
        Ok(())
    })();
    if result.is_err() {
        for (staging, leaf, mode) in staged[..published].iter().rev() {
            match mode {
                RenameMode::Exclusive => {
                    let _ = unlinkat(dir, *leaf, UnlinkatFlags::NoRemoveDir);
                }
                RenameMode::Exchange => {
                    let _ = rename_at(dir, OsStr::new(staging), dir, OsStr::new(leaf), *mode);
                }
            }
        }
    }
    for (staging, _, _) in staged {
        let _ = unlinkat(dir, staging.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    result
}

fn validate_refine_flags(args: &RefineArgs) -> Result<(), CliError> {
    let writing = args.mode.apply.is_some() || args.mode.refresh;
    match args.output.brief_file.as_deref() {
        Some(path) if path.trim().is_empty() || path == "-" => {
            return Err(CliError::usage(
                "--brief-file expects a non-blank file path other than '-'",
            ));
        }
        Some(_) if args.mode.next || writing => {
            return Err(CliError::usage("--brief-file requires refine brief mode"));
        }
        _ => {}
    }
    if let Some(checkout) = args.output.checkout.as_deref() {
        validate_absolute_path("--checkout", Path::new(checkout))?;
    }
    if args.mode.apply.is_some()
        && !args.dry_run
        && (args.verified_sha256.is_none() || args.expect_revision.is_none())
    {
        return Err(CliError::usage(
            "a live --apply requires --verified-sha256 and --expect-revision; use --dry-run to preview",
        ));
    }
    if args.output.diff && args.mode.apply.is_none() {
        return Err(CliError::usage("--diff requires --apply"));
    }
    let has_wake_flags = [
        args.tried.is_some(),
        args.written.is_some(),
        args.in_progress.is_some(),
        args.count.is_some(),
        args.limit.is_some(),
    ]
    .into_iter()
    .any(|flag| flag);
    let valid_mode = if args.mode.next {
        args.issue.is_none()
            && !(args.dry_run
                || args.validate_visual
                || args.verified_sha256.is_some()
                || args.expect_revision.is_some()
                || args.founder
                || args.action.is_some())
    } else {
        !has_wake_flags
            && (writing || !(args.dry_run || args.expect_revision.is_some()))
            && (args.mode.apply.is_some()
                || !(args.validate_visual
                    || args.verified_sha256.is_some()
                    || args.founder
                    || args.action.is_some()))
    };
    if valid_mode && args.limit != Some(0) {
        Ok(())
    } else {
        Err(CliError::usage(
            "invalid refine flag combination; use --next, <issue>, <issue> --apply <file|->, or <issue> --refresh",
        ))
    }
}

fn run_refine_next(
    rpc: RpcOptions<'_>,
    repo: String,
    args: RefineArgs,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let tried = parse_csv_positive_issues(args.tried.as_deref(), "--tried")?;
    let written = parse_csv_positive_issues(args.written.as_deref(), "--written")?;
    let in_progress = parse_csv_positive_issues(args.in_progress.as_deref(), "--in-progress")?;
    if written
        .iter()
        .any(|n| !tried.contains(n) || in_progress.contains(n))
    {
        return Err(CliError::usage(
            "written issues must be tried and not in progress",
        ));
    }
    let params = RefineNextParams {
        repo,
        tried,
        written,
        in_progress,
        count: args.count,
        goal,
        limit: args.limit,
        today: args.today,
    };
    let res: RefineNextResult = call_tracker(rpc, "refine.next", &params)?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!("refinement count: {}", res.count))?;
        for item in &res.next {
            write_stdout_line(&format!(
                "#{}: {} — {}",
                item.issue,
                item.disposition.as_str(),
                item.reasons.join("; ")
            ))?;
            if item.disposition == RefineDisposition::Adopt {
                if let Some(ref cmd) = item.command {
                    write_stdout_line(&format!("command: {cmd}"))?;
                }
            } else if let Some(ref path) = item.draft_path {
                write_stdout_line(&format!("draft_path: {path}"))?;
            }
        }
        if let Some(ref reason) = res.reason {
            let status = if res.complete { "complete" } else { "waiting" };
            write_stdout_line(&format!("{status}: {reason}"))?;
        }
        Ok(())
    })?;
    Ok(EXIT_OK)
}

fn run_refine_apply(
    rpc: RpcOptions<'_>,
    (repo, issue): (String, u64),
    args: RefineArgs,
    apply_spec: String,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let basis = resolve_optional_basis(args.founder, args.action.as_deref())?;
    let input = read_draft_input(&apply_spec)?;
    let refusal = match &input {
        Ok(draft) if apply_spec != "-" => {
            misplaced_draft(Path::new(&apply_spec), draft, &repo, issue)?
        }
        _ => None,
    };
    let draft_body = match (input, refusal) {
        (Ok(body), None) => body,
        (Ok(_), Some(finding)) | (Err(finding), _) => {
            let refused = RefineResult {
                dry_run: args.dry_run,
                issue,
                action: RefineAction::Refused,
                reasons: Vec::new(),
                base: String::new(),
                refreshed_at: None,
                revision_before: None,
                revision_after: None,
                cleared: Vec::new(),
                dropped: Vec::new(),
                labels: RefineLabelChanges::default(),
                changes: Vec::new(),
                choices: RefineChoiceChanges::default(),
                decisions: None,
                findings: vec![finding],
                gaps: Vec::new(),
                warnings: Vec::new(),
                founder_notices: Vec::new(),
            };
            return emit_apply_result(rpc.json, refused, args.output.diff);
        }
    };
    let params = RefineApplyParams {
        repo,
        issue,
        draft_body,
        verified_sha256: args.verified_sha256,
        validate_visual: args.validate_visual,
        expect_revision: args.expect_revision,
        dry_run: args.dry_run,
        basis,
        goal,
        today: args.today,
        open_pr: None,
    };
    let res: RefineResult = call_tracker(rpc, "refine.apply", &params)?;
    emit_apply_result(rpc.json, res, args.output.diff)
}

#[derive(Debug, Args)]
pub(crate) struct MeasureArgs {
    #[command(subcommand)]
    command: MeasureSubcommand,
}

#[derive(Debug, Subcommand)]
enum MeasureSubcommand {
    /// Issue a bounded performance measurement ticket.
    Ticket(MeasureTicketArgs),
    /// Atomically claim an issued performance measurement ticket.
    Claim(MeasureClaimArgs),
    /// Validate and import a versioned observation document (`--observation <file|->`).
    Import(MeasureImportArgs),
    /// Preview or file post-merge performance verification Tasks for a merged PR.
    OpenVerification(MeasureOpenVerificationArgs),
    /// Preview or republish a SHA-anchored performance decision for an open PR.
    Refresh(MeasureRefreshArgs),
}

#[derive(Debug, Args)]
struct MeasureTicketArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "ISSUE")]
    issue: u64,
    #[arg(long, value_name = "ID")]
    obligation: String,
    #[arg(long, value_name = "STAGE")]
    stage: String,
    #[arg(long, value_name = "PR")]
    pr: Option<u64>,
    #[arg(long, value_name = "ISSUE")]
    root_issue: Option<u64>,
    #[arg(long, value_name = "SHA")]
    deployed: Option<String>,
    /// Private JSON parameter object file (`-` reads stdin); read locally and never sent as a path.
    #[arg(long, value_name = "FILE_OR_DASH")]
    parameters: Option<String>,
    /// Optional local capture output file (`-` reads stdin) for capture-enabled workloads.
    #[arg(long, value_name = "FILE_OR_DASH")]
    capture_file: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct MeasureClaimArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "TICKET_ID")]
    ticket_id: String,
    #[arg(long, value_name = "NAME")]
    claimer: Option<String>,
    #[arg(long, value_name = "SECS")]
    ttl_secs: Option<u64>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct MeasureImportArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "TICKET_ID")]
    ticket_id: String,
    /// Versioned observation JSON file (`-` reads stdin); read locally (`<= 1 MiB`).
    #[arg(long, value_name = "FILE_OR_DASH")]
    observation: String,
    #[command(flatten)]
    publication: PublicationFlags,
}

#[derive(Debug, Args)]
struct MeasureOpenVerificationArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PR")]
    pr: u64,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[command(flatten)]
    publication: PublicationFlags,
}

#[derive(Debug, Args)]
struct MeasureRefreshArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PR")]
    pr: u64,
    #[command(flatten)]
    publication: PublicationFlags,
}

fn measure_action_exit(action: MeasureAction) -> i32 {
    match action {
        MeasureAction::Issued
        | MeasureAction::Claimed
        | MeasureAction::Imported
        | MeasureAction::Unchanged => EXIT_OK,
        MeasureAction::Refused => EXIT_FINDINGS,
        MeasureAction::Partial | MeasureAction::Failed => EXIT_USAGE_OR_ERROR,
    }
}

fn render_measure_ticket_result(res: &MeasureTicketResult) -> Result<(), CliError> {
    let prefix = if res.dry_run { "Preview: " } else { "" };
    let id = res
        .ticket
        .as_ref()
        .and_then(|t| t.get("id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("measurement");
    let reasons = if res.reasons.is_empty() {
        String::new()
    } else {
        format!(" ({})", res.reasons.join(", "))
    };
    write_stdout_line(&format!("{prefix}{}: {id}{reasons}", res.action.as_str()))?;
    if let Some(ref cmd) = res.command {
        let line = serde_json::to_string(&json!({
            "command": cmd,
            "environment": res.environment,
        }))
        .unwrap_or_else(|_| "{}".to_owned());
        write_stdout_line(&line)?;
    }
    for field in &res.fields {
        write_stdout_line(field)?;
    }
    if let Some(ref conf) = res.confirmation {
        let closed = if conf.closed {
            "; verification closed"
        } else {
            ""
        };
        let bug = conf.bug.map(|n| format!("; Bug #{n}")).unwrap_or_default();
        write_stdout_line(&format!(
            "Confirmation: {}; next {}{closed}{bug}",
            conf.verdict.as_str(),
            conf.next.as_str()
        ))?;
    }
    if let Some(ref dec) = res.decision {
        let dec_json = serde_json::to_string(dec).unwrap_or_else(|_| "{}".to_owned());
        write_stdout_line(&format!("Performance decision: {dec_json}"))?;
    }
    Ok(())
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("measure_publication").args(["publish", "dry_run"])))]
struct PublicationFlags {
    #[arg(long)]
    publish: bool,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_measure(rpc: RpcOptions<'_>, args: MeasureArgs) -> Result<i32, CliError> {
    match args.command {
        MeasureSubcommand::Ticket(a) => measure_ticket(rpc, a),
        MeasureSubcommand::Claim(a) => measure_claim(rpc, a),
        MeasureSubcommand::Import(a) => measure_import(rpc, a),
        MeasureSubcommand::OpenVerification(a) => measure_open_verification(rpc, a),
        MeasureSubcommand::Refresh(a) => measure_refresh(rpc, a),
    }
}

fn measure_ticket(rpc: RpcOptions<'_>, a: MeasureTicketArgs) -> Result<i32, CliError> {
    if a.issue == 0 {
        return Err(CliError::usage("--issue must be a positive integer"));
    }
    if a.parameters.as_deref() == Some("-") && a.capture_file.as_deref() == Some("-") {
        return Err(CliError::usage(
            "--parameters and --capture-file cannot both read stdin ('-')",
        ));
    }
    let stage: MeasureStage = parse_enum(&a.stage, "--stage")?;
    let parameters_json = a
        .parameters
        .as_deref()
        .map(|spec| read_body_file(spec, "--parameters"))
        .transpose()?;
    let capture_output = a
        .capture_file
        .as_deref()
        .map(|spec| read_body_file(spec, "--capture-file"))
        .transpose()?;
    let params = MeasureTicketParams {
        repo: a.repo,
        issue: a.issue,
        obligation: a.obligation,
        stage,
        pr: a.pr,
        root_issue: a.root_issue,
        deployed: a.deployed,
        parameters_json,
        capture_output,
        dry_run: a.dry_run,
    };
    let res: MeasureTicketResult = call_tracker(rpc, "measure.ticket", &params)?;
    emit_result(rpc.json, &res, || render_measure_ticket_result(&res))?;
    Ok(measure_action_exit(res.action))
}

fn measure_claim(rpc: RpcOptions<'_>, a: MeasureClaimArgs) -> Result<i32, CliError> {
    let params = MeasureClaimParams {
        repo: a.repo,
        ticket_id: a.ticket_id,
        claimer: a.claimer,
        ttl_secs: a.ttl_secs,
        dry_run: a.dry_run,
    };
    let res: MeasureTicketResult = call_tracker(rpc, "measure.claim", &params)?;
    emit_result(rpc.json, &res, || render_measure_ticket_result(&res))?;
    Ok(measure_action_exit(res.action))
}

fn measure_import(rpc: RpcOptions<'_>, a: MeasureImportArgs) -> Result<i32, CliError> {
    let observation_json = read_body_file(&a.observation, "--observation")?;
    let params = MeasureImportParams {
        repo: a.repo,
        ticket_id: a.ticket_id,
        observation_json,
        publish: a.publication.publish,
        dry_run: a.publication.dry_run,
    };
    let res: MeasureTicketResult = call_tracker(rpc, "measure.import", &params)?;
    emit_result(rpc.json, &res, || render_measure_ticket_result(&res))?;
    Ok(measure_action_exit(res.action))
}

fn measure_open_verification(
    rpc: RpcOptions<'_>,
    a: MeasureOpenVerificationArgs,
) -> Result<i32, CliError> {
    if a.pr == 0 {
        return Err(CliError::usage("--pr must be a positive integer"));
    }
    let basis = resolve_optional_basis(a.founder, a.action.as_deref())?;
    let params = MeasureOpenVerificationParams {
        repo: a.repo,
        pr: a.pr,
        publish: a.publication.publish,
        dry_run: a.publication.dry_run,
        basis,
    };
    let res: MeasureOpenVerificationResult =
        call_tracker(rpc, "measure.open_verification", &params)?;
    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        let reasons = if res.reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", res.reasons.join(", "))
        };
        write_stdout_line(&format!(
            "{prefix}{}: PR #{}{reasons}",
            res.action.as_str(),
            res.pr
        ))?;
        for row in &res.issues {
            let ver = row
                .verification_issue
                .map(|n| format!(" verification #{n}"))
                .unwrap_or_else(|| " verification issue".to_owned());
            let gates = if row.gates.is_empty() {
                String::new()
            } else {
                let list: Vec<String> = row.gates.iter().map(|n| format!("#{n}")).collect();
                format!("; gates {}", list.join(", "))
            };
            let rr = if row.reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", row.reasons.join(", "))
            };
            write_stdout_line(&format!(
                "#{}: {}{ver}{gates}{rr}",
                row.source,
                row.action.as_str()
            ))?;
        }
        Ok(())
    })?;
    Ok(match res.action {
        MeasureOpenVerificationAction::Previewed
        | MeasureOpenVerificationAction::Filed
        | MeasureOpenVerificationAction::AlreadyFiled => EXIT_OK,
        MeasureOpenVerificationAction::Refused => EXIT_FINDINGS,
        MeasureOpenVerificationAction::Partial | MeasureOpenVerificationAction::Failed => {
            EXIT_USAGE_OR_ERROR
        }
    })
}

fn measure_refresh(rpc: RpcOptions<'_>, a: MeasureRefreshArgs) -> Result<i32, CliError> {
    if a.pr == 0 {
        return Err(CliError::usage("--pr must be a positive integer"));
    }
    let params = MeasureRefreshParams {
        repo: a.repo,
        pr: a.pr,
        publish: a.publication.publish,
        dry_run: a.publication.dry_run,
    };
    let res: MeasureRefreshResult = call_tracker(rpc, "measure.refresh", &params)?;
    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        let reasons = if res.reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", res.reasons.join(", "))
        };
        write_stdout_line(&format!(
            "{prefix}{}: PR #{}{reasons}",
            res.action.as_str(),
            res.pr
        ))?;
        if let Some(ref dec) = res.decision {
            let dec_json = serde_json::to_string(dec).unwrap_or_else(|_| "{}".to_owned());
            write_stdout_line(&format!("Performance decision: {dec_json}"))?;
        }
        Ok(())
    })?;
    Ok(match res.action {
        MeasureRefreshAction::Previewed | MeasureRefreshAction::Published => EXIT_OK,
        MeasureRefreshAction::Refused => EXIT_FINDINGS,
        MeasureRefreshAction::Failed => EXIT_USAGE_OR_ERROR,
    })
}
