//! Synchronous, zero-Tokio CLI subcommands for founder-only issue refinement (`refine`)
//! and performance measurement (`measure`).
//!
//! Reads draft, parameter, and observation files locally with bounded regular-file/stdin
//! guards (`<= 1 MiB`) and NEVER passes host file paths to `foremand`.

use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Args, Subcommand};
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::{
    TrustedFileError, current_euid, open_trusted_dir_chain, read_regular_file_bounded,
};
use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, HarnessKind as Host, MeasureAction,
    MeasureClaimParams, MeasureImportParams, MeasureOpenVerificationAction,
    MeasureOpenVerificationParams, MeasureOpenVerificationResult, MeasureRefreshAction,
    MeasureRefreshParams, MeasureRefreshResult, MeasureStage, MeasureTicketParams,
    MeasureTicketResult, RefineAction, RefineApplyParams, RefineBriefAction, RefineBriefIssue,
    RefineBriefParams, RefineBriefPayload, RefineBriefResult, RefineChoiceChanges,
    RefineDisposition, RefineLabelChanges, RefineNextParams, RefineNextResult, RefineRefreshParams,
    RefineResult, RefineSectionChange,
};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, openat};
use nix::sys::stat::{Mode, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use ring::rand::{SystemRandom, generate};
use serde::Serialize;
use serde_json::{Value, json};

use crate::RpcOptions;
use crate::atomic_rename::{RenameMode, rename_at};
use crate::goal_flags::GoalFlags;
use crate::skills;
use crate::tracker::{call_tracker, parse_enum, read_body_file, resolve_optional_basis};
use crate::upgrade::validate_absolute_path;

const MAX_LOCAL_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Args)]
pub(crate) struct RefineArgs {
    /// Repository slug (`owner/repo`).
    #[arg(value_name = "REPO")]
    repo: String,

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

    /// Initial refinement slot count for this wake (`--next`).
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

    /// Require the live issue body SHA-256 to match before writing.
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

pub(crate) fn run_refine(rpc: RpcOptions<'_>, args: RefineArgs) -> Result<i32, CliError> {
    validate_refine_flags(&args)?;
    let mut args = args;
    let goal = std::mem::take(&mut args.goal).into_wire()?;

    if args.mode.next {
        return run_refine_next(rpc, args, goal);
    }

    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("refine requires --next or a positive <ISSUE> number"))?;

    if let Some(spec) = args.mode.apply.take() {
        return run_refine_apply(rpc, args, issue, spec, goal);
    }

    if args.mode.refresh {
        let params = RefineRefreshParams {
            repo: args.repo,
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

    run_refine_brief(rpc, args, issue, goal)
}

fn run_refine_brief(
    rpc: RpcOptions<'_>,
    args: RefineArgs,
    issue: u64,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let params = RefineBriefParams {
        repo: args.repo,
        issue,
        goal,
        force: args.mode.force,
        today: args.today,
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
        drafter_assignment_path,
        verifier_assignment_path,
        correction_assignment_path,
    ] = write_brief_with_assignments(path, args, result, text)?;
    let base = brief.lane.as_ref().and_then(|lane| lane["base"].as_str());
    let output = BriefFileResult {
        version: brief.version,
        repo: &brief.repo,
        issue: &brief.issue,
        action: result.action,
        draft_path: &brief.draft_path,
        brief_path: path,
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
    text: &str,
) -> Result<[PathBuf; 3], CliError> {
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
    let render = |template: &str| {
        let rendered = skills::markdown(template, args.host).map_err(CliError::runtime)?;
        Ok::<_, CliError>(
            rendered
                .replace("{{checklist_path}}", &checklist)
                .replace("{{checkout}}", checkout)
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
    Ok([drafter_file, verifier_file, correction_file].map(|leaf| brief_path.with_file_name(leaf)))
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

fn write_brief_file(parent: &Path, files: [(&str, &str); 4]) -> io::Result<()> {
    let dir = open_trusted_dir_chain(parent, Some(current_euid())).map_err(io::Error::other)?;
    let locked = Flock::lock(dir, FlockArg::LockExclusive).map_err(|(_, err)| err)?;
    let dir = locked.as_fd();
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
    args: RefineArgs,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let tried = parse_csv_positive_issues(args.tried.as_deref(), "--tried")?;
    let written = parse_csv_positive_issues(args.written.as_deref(), "--written")?;
    let in_progress = parse_csv_positive_issues(args.in_progress.as_deref(), "--in-progress")?;
    if (args.count.is_none() && (!tried.is_empty() || !in_progress.is_empty()))
        || written
            .iter()
            .any(|n| !tried.contains(n) || in_progress.contains(n))
    {
        return Err(CliError::usage(
            "count is required after a wake starts; written must be tried and finished",
        ));
    }
    let params = RefineNextParams {
        repo: args.repo,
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
    args: RefineArgs,
    issue: u64,
    apply_spec: String,
    goal: Option<Value>,
) -> Result<i32, CliError> {
    let basis = resolve_optional_basis(args.founder, args.action.as_deref())?;
    let draft_body = match read_draft_input(&apply_spec)? {
        Ok(body) => body,
        Err(missing_finding) => {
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
                findings: vec![missing_finding],
                gaps: Vec::new(),
                warnings: Vec::new(),
                founder_notices: Vec::new(),
            };
            return emit_apply_result(rpc.json, refused, args.output.diff);
        }
    };
    let params = RefineApplyParams {
        repo: args.repo,
        issue,
        draft_body,
        verified_sha256: args.verified_sha256,
        validate_visual: args.validate_visual,
        expect_revision: args.expect_revision,
        dry_run: args.dry_run,
        basis,
        goal,
        today: args.today,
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
