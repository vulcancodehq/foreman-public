//! Synchronous, zero-Tokio CLI subcommands for founder-only GitHub tracker writes:
//! `issue-write`, `decide`, `hold`, `pr-close`, `pr-ready`, `rearm`, `disarm`,
//! `retire`, `design`, and `issue-intake`.

use std::io::{self, Read as _};
use std::path::Path;
use std::str::FromStr;

use clap::{ArgGroup, Args};
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::{IpcError, TrustedFileError, read_regular_file_bounded};
use foreman_protocol::observability::{ClosureGapKind, LeakedStage};
use foreman_protocol::{
    AppendQuestionTarget, AuthorityAction, AuthorityBasis, BlockerRef, DecideParams, DecideResult,
    DecideStatus, DecisionAuthor, DesignAction, DesignEligibility, DesignMode, DesignParams,
    DesignResult, DisarmAction, DisarmParams, DisarmResult, EXIT_FINDINGS, EXIT_OK,
    EXIT_USAGE_OR_ERROR, FilingBasis, HoldParams, HoldResult, HoldStatus, IssueCloseMode,
    IssueIntakeParams, IssueIntakeResult, IssueIntakeTarget, IssueLinkage, IssueWriteAction,
    IssueWriteOp, IssueWriteParams, IssueWriteResult, PrCloseAction, PrCloseParams, PrCloseResult,
    PrReadyAction, PrReadyParams, PrReadyResult, QuestionOwner, RearmAction, RearmParams,
    RearmResult, RetireAction, RetireParams, RetireResult, TrackerKind,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::RpcOptions;
use crate::rpc_client::RpcClientError;

/// Maximum UTF-8 bytes read locally from `--body-file <path|->` (1 MiB).
const MAX_BODY_FILE_BYTES: usize = 1024 * 1024;

pub(crate) fn call_tracker<P: Serialize, R: DeserializeOwned>(
    rpc: RpcOptions<'_>,
    op: &str,
    params: &P,
) -> Result<R, CliError> {
    let raw = rpc.call_unary_raw(op, params).map_err(|err| match err {
        RpcClientError::Ipc(IpcError::Remote { code, message, .. }) => {
            let exit = if code == "conflict" {
                EXIT_FINDINGS
            } else {
                EXIT_USAGE_OR_ERROR
            };
            CliError::runtime_coded(message, Some(code), exit)
        }
        other => CliError::runtime(other.to_string()),
    })?;
    serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid {op} response: {e}")))
}

pub(crate) fn parse_enum<T: FromStr>(raw: &str, flag: &str) -> Result<T, CliError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(raw).map_err(|e| CliError::usage(format!("invalid {flag}: {e}")))
}

/// Reads `--body-file <path|->` locally in `foreman-cli` (never sends host paths to `foremand`).
///
/// - `-` reads bounded UTF-8 from stdin (`<= 1 MiB`).
/// - Any other value uses `read_regular_file_bounded` (`O_NONBLOCK` + `fstat` regular-file guard).
pub(crate) fn read_body_file(spec: &str, flag: &str) -> Result<String, CliError> {
    if spec == "-" {
        let mut buf = Vec::new();
        io::stdin()
            .lock()
            .take((MAX_BODY_FILE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| CliError::runtime(format!("failed to read stdin for {flag}: {e}")))?;
        if buf.len() > MAX_BODY_FILE_BYTES {
            return Err(CliError::usage(format!(
                "{flag} stdin exceeds maximum allowed size of {MAX_BODY_FILE_BYTES} bytes"
            )));
        }
        return String::from_utf8(buf)
            .map_err(|_| CliError::usage(format!("{flag} stdin is not valid UTF-8")));
    }
    let path = Path::new(spec);
    let buf = read_regular_file_bounded(path, MAX_BODY_FILE_BYTES).map_err(|err| match err {
        TrustedFileError::InvalidSize { .. }
        | TrustedFileError::NotRegularFile { .. }
        | TrustedFileError::UnsafePath { .. } => CliError::usage(format!("{flag}: {err}")),
        other => CliError::runtime(format!("failed to read {flag}: {other}")),
    })?;
    String::from_utf8(buf)
        .map_err(|_| CliError::usage(format!("{flag} {} is not valid UTF-8", path.display())))
}

fn parse_blocker(raw: &str, flag: &str) -> Result<BlockerRef, CliError> {
    if let Some((repo, num_str)) = raw.split_once('#') {
        let number = parse_positive_u64(num_str, flag)?;
        if repo.trim().is_empty() || !repo.contains('/') {
            return Err(CliError::usage(format!(
                "{flag} expects <n> or <owner/repo>#<n>, got {raw:?}"
            )));
        }
        Ok(BlockerRef {
            number,
            repo: Some(repo.to_owned()),
        })
    } else {
        Ok(BlockerRef {
            number: parse_positive_u64(raw, flag)?,
            repo: None,
        })
    }
}

fn parse_positive_u64(raw: &str, flag: &str) -> Result<u64, CliError> {
    let trimmed = raw.strip_prefix('#').unwrap_or(raw);
    if trimmed.is_empty() || trimmed.starts_with('0') {
        return Err(CliError::usage(format!(
            "{flag} must be a positive integer, got {raw:?}"
        )));
    }
    trimmed
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage(format!("{flag} must be a positive integer, got {raw:?}")))
}

fn resolve_required_basis(
    founder: bool,
    action: Option<&str>,
    context: &str,
) -> Result<AuthorityBasis, CliError> {
    match (founder, action) {
        (true, None) => Ok(AuthorityBasis::Founder),
        (false, Some(raw)) => Ok(AuthorityBasis::Action {
            action: parse_enum(raw, "--action")?,
        }),
        _ => Err(CliError::usage(format!(
            "{context} requires exactly one of --founder or --action <class>"
        ))),
    }
}

pub(crate) fn resolve_optional_basis(
    founder: bool,
    action: Option<&str>,
) -> Result<Option<AuthorityBasis>, CliError> {
    match (founder, action) {
        (true, Some(_)) => Err(CliError::usage(
            "--founder and --action are mutually exclusive",
        )),
        (true, None) => Ok(Some(AuthorityBasis::Founder)),
        (false, Some(raw)) => Ok(Some(AuthorityBasis::Action {
            action: parse_enum(raw, "--action")?,
        })),
        (false, None) => Ok(None),
    }
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("issue_write_mode").args(["create", "append_decision", "append_question", "migrate_question", "close", "reclassify_agent"])))]
#[command(group(ArgGroup::new("issue_close_kind").args(["merged_pr", "completed_epic", "not_planned", "duplicate_of"])))]
#[command(group(ArgGroup::new("closure_link").args(["remediation_for", "add_sub_issue"]).multiple(true)))]
pub(crate) struct IssueWriteArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "ISSUE")]
    issue: Option<u64>,
    #[arg(long)]
    reclassify_agent: bool,
    #[arg(long, value_name = "BASIS")]
    basis: Option<String>,
    #[arg(long, value_name = "TEXT")]
    title: Option<String>,
    #[arg(long = "type", value_name = "TYPE")]
    issue_type: Option<String>,
    #[arg(long = "label", value_name = "LABEL")]
    labels: Vec<String>,
    #[arg(long = "set-label", value_name = "LABEL")]
    set_labels: Vec<String>,
    #[arg(long, value_name = "TITLE")]
    milestone: Option<String>,
    #[arg(long, value_name = "PATH_OR_DASH")]
    body_file: Option<String>,
    #[arg(long, value_name = "SHA256")]
    expect_revision: Option<String>,
    #[arg(long, value_name = "LABEL")]
    add_label: Option<String>,
    #[arg(long, value_name = "LABEL")]
    remove_label: Option<String>,
    #[arg(long, value_name = "TARGET")]
    add_blocked_by: Option<String>,
    #[arg(long, value_name = "TARGET")]
    remove_blocked_by: Option<String>,
    #[arg(long, value_name = "ISSUE")]
    add_sub_issue: Option<u64>,
    #[arg(long, value_name = "TARGET")]
    blocked_by: Option<String>,
    #[arg(long, value_name = "ISSUE")]
    parent: Option<u64>,
    #[arg(long, value_name = "ISSUE")]
    prerequisite_of: Option<u64>,
    /// File one closure remediation gap for the reviewed carrier issue.
    #[arg(long, value_name = "CARRIER", requires = "create", conflicts_with = "unmanaged",
        value_parser = clap::value_parser!(u64).range(1..))]
    remediation_for: Option<u64>,
    /// Why the closure review found the gap: intent_gap, sibling_parity, deferred_scope,
    /// impl_escape, policy_gate, prod_verify or hygiene.
    #[arg(long, value_name = "KIND", requires = "leaked_stage", requires = "closure_link",
        conflicts_with_all = ["append_decision", "append_question", "migrate_question", "close", "reclassify_agent", "unmanaged"], value_parser = ClosureGapKind::from_str)]
    gap_kind: Option<ClosureGapKind>,
    /// The stage that let the gap through: investigation, refiner, verifier, implementer,
    /// pair_reviewer, tooling or post_deploy.
    #[arg(long, value_name = "STAGE", requires = "gap_kind", value_parser = LeakedStage::from_str)]
    leaked_stage: Option<LeakedStage>,
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
    #[arg(long, value_name = "AUTHOR")]
    by: Option<String>,
    #[arg(long, value_name = "TEXT")]
    summary: Option<String>,
    #[arg(long, value_name = "OWNER")]
    owner: Option<String>,
    #[arg(long, value_name = "Q<N>")]
    question: Option<String>,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long, value_name = "YYYY-MM-DD")]
    decision: Option<String>,
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    filing: FilingFlags,
    #[command(flatten)]
    append: AppendFlags,
    #[command(flatten)]
    closing: CloseFlags,
}

#[derive(Debug, Args)]
struct FilingFlags {
    #[arg(long)]
    create: bool,
    #[arg(long)]
    unmanaged: bool,
}

#[derive(Debug, Args)]
struct AppendFlags {
    #[arg(long)]
    append_decision: bool,
    #[arg(long)]
    append_question: bool,
    #[arg(long, value_name = "HEADING")]
    migrate_question: Option<String>,
}

#[derive(Debug, Args)]
struct CloseFlags {
    #[arg(long)]
    close: bool,
    #[arg(long, value_name = "PR")]
    merged_pr: Option<u64>,
    #[arg(long)]
    completed_epic: bool,
    #[arg(long)]
    not_planned: bool,
    #[arg(long, value_name = "ISSUE")]
    duplicate_of: Option<u64>,
}

pub(crate) fn run_issue_write(rpc: RpcOptions<'_>, args: IssueWriteArgs) -> Result<i32, CliError> {
    let mut args = args;
    let repo = std::mem::take(&mut args.repo);
    let dry_run = args.dry_run;
    let op = if args.filing.create {
        issue_create(args)
    } else if args.append.append_decision {
        issue_append_decision(args)
    } else if args.append.append_question {
        issue_append_question(args)
    } else if let Some(heading) = args.append.migrate_question.take() {
        issue_migrate_question(args, heading)
    } else if args.closing.close {
        issue_close(args)
    } else if args.reclassify_agent {
        issue_reclassify(args)
    } else {
        issue_edit(args)
    }?;

    let res: IssueWriteResult = call_tracker(
        rpc,
        "tracker.issue_write",
        &IssueWriteParams { repo, dry_run, op },
    )?;

    emit_result(rpc.json, &res, || {
        let line = match res.action {
            IssueWriteAction::Refused => format!("refused: {}", res.reasons.join("; ")),
            IssueWriteAction::Failed | IssueWriteAction::Uncertain => {
                format!("{}: {}", res.action, res.reasons.join("; "))
            }
            IssueWriteAction::Created => {
                if res.dry_run {
                    "would create".to_owned()
                } else {
                    format!(
                        "created #{} {}",
                        res.issue.map_or("?".into(), |n| n.to_string()),
                        res.url.as_deref().unwrap_or("")
                    )
                }
            }
            _ => format!(
                "{}#{}: {}",
                if res.dry_run { "Preview: " } else { "" },
                res.issue.unwrap_or(0),
                res.action
            ),
        };
        write_stdout_line(&line)?;
        if let Some(ref heading) = res.heading {
            write_stdout_line(heading)?;
        }
        if let Some(ref rev) = res.revision_after {
            write_stdout_line(&format!("revision: {rev}"))?;
        }
        Ok(())
    })?;

    let code = if res
        .hold
        .as_ref()
        .is_some_and(|h| matches!(h.status, HoldStatus::Failed | HoldStatus::Partial))
        || matches!(
            res.action,
            IssueWriteAction::Uncertain | IssueWriteAction::Failed
        ) {
        EXIT_USAGE_OR_ERROR
    } else if res.action == IssueWriteAction::Refused {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    };
    Ok(code)
}

fn issue_create(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    if args.issue.is_some() {
        return Err(CliError::usage(
            "--create does not accept an issue number positional",
        ));
    }
    let basis_raw = args.basis.as_deref().ok_or_else(|| {
        CliError::usage("issue creation requires --basis <blocking|founder-request>")
    })?;
    let basis = match parse_enum(basis_raw, "--basis")? {
        FilingBasis::Blocking if args.founder && args.remediation_for.is_some() => {
            FilingBasis::FounderRequest
        }
        basis => basis,
    };
    let title = args
        .title
        .ok_or_else(|| CliError::usage("--create requires --title <text>"))?;
    let body_spec = args
        .body_file
        .as_deref()
        .ok_or_else(|| CliError::usage("--create requires --body-file <path|->"))?;
    let body = read_body_file(body_spec, "--body-file")?;
    let blocked_by = args
        .blocked_by
        .as_deref()
        .map(|b| parse_blocker(b, "--blocked-by"))
        .transpose()?;
    let op = if args.filing.unmanaged {
        IssueWriteOp::CreateUnmanaged {
            basis,
            title,
            issue_type: args.issue_type,
            labels: args.labels,
            milestone: args.milestone,
            blocked_by,
            parent: args.parent,
            body,
        }
    } else if args.issue_type.as_deref() == Some("Epic") {
        if blocked_by.is_some()
            || args.prerequisite_of.is_some()
            || args.reason.is_some()
            || args.parent.is_some()
            || args.remediation_for.is_some()
            || args.gap_kind.is_some()
        {
            return Err(CliError::usage(
                "Epic creation refuses --blocked-by, --prerequisite-of, --reason, --parent, --remediation-for, and --gap-kind",
            ));
        }
        IssueWriteOp::CreateEpic {
            basis,
            title,
            labels: args.labels,
            milestone: args.milestone,
            body,
        }
    } else {
        let issue_type = args
            .issue_type
            .ok_or_else(|| CliError::usage("--create requires --type <Task|Bug|Feature|Epic>"))?;
        let linkage = issue_linkage(blocked_by, args.prerequisite_of, args.reason)?;
        IssueWriteOp::Create {
            basis,
            title,
            issue_type,
            labels: args.labels,
            milestone: args.milestone,
            linkage,
            parent: args.parent,
            remediation_for: args.remediation_for,
            gap_kind: args.gap_kind,
            leaked_stage: args.leaked_stage,
            body,
        }
    };
    Ok(op)
}

fn issue_append_decision(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--append-decision requires <issue>"))?;
    let by_raw = args
        .by
        .as_deref()
        .ok_or_else(|| CliError::usage("--append-decision requires --by <founder|coordinator>"))?;
    let by: DecisionAuthor = parse_enum(by_raw, "--by")?;
    let body_spec = args
        .body_file
        .as_deref()
        .ok_or_else(|| CliError::usage("--append-decision requires --body-file <path|->"))?;
    let body = read_body_file(body_spec, "--body-file")?;
    Ok(IssueWriteOp::AppendDecision {
        issue,
        by,
        summary: args.summary,
        body,
        expect_revision: args.expect_revision,
        add_label: args.add_label,
        remove_label: args.remove_label,
    })
}

fn issue_append_question(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--append-question requires <issue>"))?;
    let owner_raw = args.owner.as_deref().ok_or_else(|| {
        CliError::usage("--append-question requires --owner <founder|coordinator|investigation>")
    })?;
    let owner: QuestionOwner = parse_enum(owner_raw, "--owner")?;
    let target = match owner {
        QuestionOwner::Founder => AppendQuestionTarget::Founder {
            basis: resolve_required_basis(
                args.founder,
                args.action.as_deref(),
                "--append-question --owner founder",
            )?,
        },
        QuestionOwner::Coordinator => {
            if args.founder || args.action.is_some() {
                return Err(CliError::usage(
                    "--founder/--action is only valid with --owner founder",
                ));
            }
            AppendQuestionTarget::Coordinator
        }
        QuestionOwner::Investigation => {
            if args.founder || args.action.is_some() {
                return Err(CliError::usage(
                    "--founder/--action is only valid with --owner founder",
                ));
            }
            AppendQuestionTarget::Investigation
        }
    };
    let body_spec = args
        .body_file
        .as_deref()
        .ok_or_else(|| CliError::usage("--append-question requires --body-file <path|->"))?;
    let body = read_body_file(body_spec, "--body-file")?;
    Ok(IssueWriteOp::AppendQuestion {
        issue,
        target,
        body,
        expect_revision: args.expect_revision,
        add_label: args.add_label,
        remove_label: args.remove_label,
    })
}

fn issue_migrate_question(args: IssueWriteArgs, heading: String) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--migrate-question requires <issue>"))?;
    let question = args
        .question
        .ok_or_else(|| CliError::usage("--migrate-question requires --question Q<n>"))?;
    let owner_raw = args.owner.as_deref().ok_or_else(|| {
        CliError::usage("--migrate-question requires --owner <founder|coordinator|investigation>")
    })?;
    let owner: QuestionOwner = parse_enum(owner_raw, "--owner")?;
    Ok(IssueWriteOp::MigrateQuestion {
        issue,
        heading,
        question,
        owner,
        expect_revision: args.expect_revision,
        add_label: args.add_label,
        remove_label: args.remove_label,
    })
}

fn issue_close(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--close requires <issue>"))?;
    let mode = if let Some(pr) = args.closing.merged_pr {
        IssueCloseMode::MergedPr { merged_pr: pr }
    } else if args.closing.completed_epic {
        IssueCloseMode::CompletedEpic
    } else if args.closing.not_planned {
        let decision = args.decision.ok_or_else(|| {
            CliError::usage("--close --not-planned requires --decision <YYYY-MM-DD>")
        })?;
        let basis = resolve_required_basis(
            args.founder,
            args.action.as_deref(),
            "--close --not-planned",
        )?;
        IssueCloseMode::NotPlanned { decision, basis }
    } else if let Some(dup) = args.closing.duplicate_of {
        let decision = args.decision.ok_or_else(|| {
            CliError::usage("--close --duplicate-of requires --decision <YYYY-MM-DD>")
        })?;
        let basis = resolve_required_basis(
            args.founder,
            args.action.as_deref(),
            "--close --duplicate-of",
        )?;
        IssueCloseMode::Duplicate {
            duplicate_of: dup,
            decision,
            basis,
        }
    } else {
        return Err(CliError::usage(
            "--close requires exactly one of --merged-pr, --completed-epic, --not-planned, or --duplicate-of",
        ));
    };
    Ok(IssueWriteOp::Close {
        issue,
        close_mode: mode,
    })
}

fn issue_reclassify(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("--reclassify-agent requires <issue>"))?;
    let decision = args
        .decision
        .ok_or_else(|| CliError::usage("--reclassify-agent requires --decision <YYYY-MM-DD>"))?;
    let basis = resolve_required_basis(args.founder, args.action.as_deref(), "--reclassify-agent")?;
    Ok(IssueWriteOp::ReclassifyAgent {
        issue,
        decision,
        basis,
    })
}

fn issue_edit(args: IssueWriteArgs) -> Result<IssueWriteOp, CliError> {
    let issue = args
        .issue
        .filter(|&n| n > 0)
        .ok_or_else(|| CliError::usage("issue-write edit requires <issue>"))?;
    let body = args
        .body_file
        .as_deref()
        .map(|spec| read_body_file(spec, "--body-file"))
        .transpose()?;
    let add_blocked_by = args
        .add_blocked_by
        .as_deref()
        .map(|b| parse_blocker(b, "--add-blocked-by"))
        .transpose()?;
    let remove_blocked_by = args
        .remove_blocked_by
        .as_deref()
        .map(|b| parse_blocker(b, "--remove-blocked-by"))
        .transpose()?;
    Ok(IssueWriteOp::Edit {
        issue,
        body,
        expect_revision: args.expect_revision,
        add_label: args.add_label,
        remove_label: args.remove_label,
        set_labels: args.set_labels,
        issue_type: args.issue_type,
        milestone: args.milestone,
        add_blocked_by,
        remove_blocked_by,
        add_sub_issue: args.add_sub_issue,
        parent: args.parent,
        gap_kind: args.gap_kind,
        leaked_stage: args.leaked_stage,
    })
}

fn issue_linkage(
    blocked_by: Option<BlockerRef>,
    prerequisite_of: Option<u64>,
    reason: Option<String>,
) -> Result<IssueLinkage, CliError> {
    let linkage = match (blocked_by, prerequisite_of, reason) {
        (Some(blocker), None, None) => IssueLinkage::BlockedBy { blocker },
        (None, Some(issue), Some(reason)) => IssueLinkage::PrerequisiteOf { issue, reason },
        (None, None, None) => IssueLinkage::None,
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(CliError::usage(
                "--blocked-by cannot be combined with --prerequisite-of or --reason",
            ));
        }
        (None, Some(_), None) | (None, None, Some(_)) => {
            return Err(CliError::usage(
                "--prerequisite-of and --reason must be supplied together",
            ));
        }
    };
    Ok(linkage)
}

#[derive(Debug, Args)]
pub(crate) struct DecideArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "ISSUE")]
    issue: u64,
    #[arg(long, value_name = "Q<N>")]
    question: String,
    #[arg(long, value_name = "TEXT")]
    summary: String,
    #[arg(long, value_name = "PATH_OR_DASH")]
    body_file: String,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long, value_name = "SHA256")]
    expect_revision: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_decide(rpc: RpcOptions<'_>, args: DecideArgs) -> Result<i32, CliError> {
    if args.issue == 0 {
        return Err(CliError::usage("issue number must be positive"));
    }
    let basis = resolve_required_basis(args.founder, args.action.as_deref(), "decide")?;
    let body = read_body_file(&args.body_file, "--body-file")?;
    let res: DecideResult = call_tracker(
        rpc,
        "tracker.decide",
        &DecideParams {
            repo: args.repo,
            issue: args.issue,
            question: args.question,
            summary: args.summary,
            body,
            basis,
            expect_revision: args.expect_revision,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        let detail = if res.reasons.is_empty() {
            String::new()
        } else {
            format!(": {}", res.reasons.join("; "))
        };
        write_stdout_line(&format!("{prefix}{}{detail}", res.status))?;
        write_stdout_line(res.heading.as_deref().unwrap_or("No answer planned"))?;
        write_stdout_line(&format!(
            "Revision: {}",
            res.revision_after.as_deref().unwrap_or("unknown")
        ))?;
        write_stdout_line(&format!(
            "Steps: body {}, gate {}",
            res.steps.body, res.steps.gate
        ))?;
        Ok(())
    })?;

    Ok(match res.status {
        DecideStatus::Answered | DecideStatus::AlreadyAnswered => EXIT_OK,
        DecideStatus::Refused | DecideStatus::AnsweredGateKept => EXIT_FINDINGS,
        DecideStatus::Partial | DecideStatus::Failed => EXIT_USAGE_OR_ERROR,
    })
}

#[derive(Debug, Args)]
pub(crate) struct HoldArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "ISSUE")]
    issue: u64,
    #[arg(long, value_name = "BLOCKER")]
    until: String,
    #[arg(long, value_name = "TEXT")]
    reason: String,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_hold(rpc: RpcOptions<'_>, args: HoldArgs) -> Result<i32, CliError> {
    if args.issue == 0 {
        return Err(CliError::usage("issue number must be positive"));
    }
    let until = parse_positive_u64(&args.until, "--until")?;
    let res: HoldResult = call_tracker(
        rpc,
        "tracker.hold",
        &HoldParams {
            repo: args.repo,
            issue: args.issue,
            until,
            reason: args.reason,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        write_stdout_line(&format!(
            "{prefix}{}: #{} hold until #{}",
            res.status, res.issue, res.until
        ))?;
        write_stdout_line(res.heading.as_deref().unwrap_or("No hold planned"))?;
        write_stdout_line(&format!(
            "Steps: link {}, body {}",
            res.steps.link, res.steps.body
        ))?;
        if !res.reasons.is_empty() {
            write_stdout_line(&res.reasons.join("; "))?;
        }
        Ok(())
    })?;

    Ok(match res.status {
        HoldStatus::Held | HoldStatus::AlreadyHeld => EXIT_OK,
        HoldStatus::Refused => EXIT_FINDINGS,
        HoldStatus::Partial | HoldStatus::Failed => EXIT_USAGE_OR_ERROR,
    })
}

#[derive(Debug, Args)]
pub(crate) struct PrCloseArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "PR")]
    pr: u64,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_pr_close(rpc: RpcOptions<'_>, args: PrCloseArgs) -> Result<i32, CliError> {
    if args.pr == 0 {
        return Err(CliError::usage("PR number must be positive"));
    }
    let basis = resolve_required_basis(args.founder, args.action.as_deref(), "pr-close")?;
    if let AuthorityBasis::Action { action } = basis
        && action != AuthorityAction::PrClosure
    {
        return Err(CliError::usage(
            "pr-close requires --founder or --action pr-closure",
        ));
    }
    let res: PrCloseResult = call_tracker(
        rpc,
        "tracker.pr_close",
        &PrCloseParams {
            repo: args.repo,
            pr: args.pr,
            basis,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let verb = if res.dry_run && res.action == PrCloseAction::Closed {
            "would close".to_owned()
        } else {
            res.action.to_string()
        };
        let detail = if res.reasons.is_empty() {
            String::new()
        } else {
            format!(": {}", res.reasons.join("; "))
        };
        write_stdout_line(&format!("PR #{}: {verb}{detail}", res.pr))
    })?;

    Ok(match res.action {
        PrCloseAction::Closed => EXIT_OK,
        PrCloseAction::Refused => EXIT_FINDINGS,
        PrCloseAction::Failed => EXIT_USAGE_OR_ERROR,
    })
}

#[derive(Debug, Args)]
pub(crate) struct PrReadyArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "PR")]
    pr: u64,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_pr_ready(rpc: RpcOptions<'_>, args: PrReadyArgs) -> Result<i32, CliError> {
    if args.pr == 0 {
        return Err(CliError::usage("PR number must be positive"));
    }
    let res: PrReadyResult = call_tracker(
        rpc,
        "tracker.pr_ready",
        &PrReadyParams {
            repo: args.repo,
            pr: args.pr,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let verb = if res.dry_run && res.action == PrReadyAction::Ready {
            "would mark ready".to_owned()
        } else {
            res.action.to_string()
        };
        let detail = if res.reasons.is_empty() {
            String::new()
        } else {
            format!(": {}", res.reasons.join("; "))
        };
        write_stdout_line(&format!("PR #{}: {verb}{detail}", res.pr))
    })?;

    Ok(match res.action {
        PrReadyAction::Ready | PrReadyAction::Skipped => EXIT_OK,
        PrReadyAction::Refused => EXIT_FINDINGS,
        PrReadyAction::Failed => EXIT_USAGE_OR_ERROR,
    })
}

#[derive(Debug, Args)]
struct RearmOverrideArgs {
    #[arg(long)]
    environment_resolved: bool,
    #[arg(long)]
    performance_measured: bool,
    /// Allow re-arming a named PR that is not positively linked to a local lane.
    #[arg(long)]
    confirm_unlinked: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RearmArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PR")]
    pr: Option<u64>,
    #[command(flatten)]
    overrides: RearmOverrideArgs,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_rearm(rpc: RpcOptions<'_>, args: RearmArgs) -> Result<i32, CliError> {
    if args.overrides.environment_resolved && args.overrides.performance_measured {
        return Err(CliError::usage(
            "--performance-measured cannot be combined with --environment-resolved",
        ));
    }
    if (args.overrides.environment_resolved || args.overrides.performance_measured)
        && args.pr.is_none()
    {
        return Err(CliError::usage(
            "--environment-resolved and --performance-measured require --pr",
        ));
    }
    if args.overrides.confirm_unlinked && args.pr.is_none() {
        return Err(CliError::usage("--confirm-unlinked requires --pr"));
    }
    let res: RearmResult = call_tracker(
        rpc,
        "tracker.rearm",
        &RearmParams {
            repo: args.repo,
            pr: args.pr,
            environment_resolved: args.overrides.environment_resolved,
            performance_measured: args.overrides.performance_measured,
            confirm_unlinked: args.overrides.confirm_unlinked.into(),
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        for item in &res.results {
            let dry = if item.dry_run { "dry run: " } else { "" };
            let detail = if item.action == RearmAction::Armed {
                String::new()
            } else {
                format!(": {}", item.reason)
            };
            write_stdout_line(&format!("PR #{}: {dry}{}{detail}", item.pr, item.action))?;
        }
        Ok(())
    })?;

    Ok(res.exit_code)
}

#[derive(Debug, Args)]
pub(crate) struct DisarmArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PR")]
    pr: Option<u64>,
    #[arg(long, value_name = "ISSUE")]
    late_conflict: Option<u64>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_disarm(rpc: RpcOptions<'_>, args: DisarmArgs) -> Result<i32, CliError> {
    if args.late_conflict.is_some() && args.pr.is_none() {
        return Err(CliError::usage("--late-conflict requires --pr"));
    }
    let res: DisarmResult = call_tracker(
        rpc,
        "tracker.disarm",
        &DisarmParams {
            repo: args.repo,
            pr: args.pr,
            late_conflict: args.late_conflict,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        for item in &res.results {
            let dry = if item.dry_run { "dry run: " } else { "" };
            let detail = if matches!(item.action, DisarmAction::Skipped | DisarmAction::Refused) {
                format!(": {}", item.reason)
            } else {
                String::new()
            };
            write_stdout_line(&format!("PR #{}: {dry}{}{detail}", item.pr, item.action))?;
        }
        Ok(())
    })?;

    Ok(res.exit_code)
}

#[derive(Debug, Args)]
pub(crate) struct RetireArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "ISSUE")]
    issue: u64,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_retire(rpc: RpcOptions<'_>, args: RetireArgs) -> Result<i32, CliError> {
    if args.issue == 0 {
        return Err(CliError::usage("issue number must be positive"));
    }
    let basis = resolve_required_basis(args.founder, args.action.as_deref(), "retire")?;
    let res: RetireResult = call_tracker(
        rpc,
        "tracker.retire",
        &RetireParams {
            repo: args.repo,
            issue: args.issue,
            basis,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        write_stdout_line(&format!("{prefix}Issue #{}: {}", res.issue, res.action))?;
        if !res.reasons.is_empty() {
            write_stdout_line(&format!("Reason: {}", res.reasons.join("; ")))?;
        }
        Ok(())
    })?;

    Ok(if res.action == RetireAction::Refused {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

#[derive(Debug, Args)]
pub(crate) struct DesignArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(value_name = "ISSUE")]
    issue: u64,
    #[arg(long)]
    file: bool,
    #[arg(long, value_name = "ISSUE")]
    adopt: Option<u64>,
    #[arg(long)]
    founder: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_design(rpc: RpcOptions<'_>, args: DesignArgs) -> Result<i32, CliError> {
    if args.issue == 0 {
        return Err(CliError::usage("product issue number must be positive"));
    }
    if args.file && args.adopt.is_some() {
        return Err(CliError::usage("--file and --adopt are mutually exclusive"));
    }
    let mode = if let Some(adopt_issue) = args.adopt {
        let basis = resolve_required_basis(args.founder, args.action.as_deref(), "design --adopt")?;
        if let AuthorityBasis::Action { action } = basis
            && action != AuthorityAction::DesignAdoption
        {
            return Err(CliError::usage(
                "design requires --founder or --action design-adoption",
            ));
        }
        DesignMode::Adopt { adopt_issue, basis }
    } else if args.file {
        let basis = resolve_optional_basis(args.founder, args.action.as_deref())?;
        if let Some(AuthorityBasis::Action { action }) = basis
            && action != AuthorityAction::DesignAdoption
        {
            return Err(CliError::usage(
                "design requires --founder or --action design-adoption",
            ));
        }
        DesignMode::File { basis }
    } else {
        if args.founder || args.action.is_some() || args.dry_run {
            return Err(CliError::usage(
                "--founder, --action, and --dry-run require --file or --adopt",
            ));
        }
        DesignMode::Report
    };

    let res: DesignResult = call_tracker(
        rpc,
        "tracker.design",
        &DesignParams {
            repo: args.repo,
            product: args.issue,
            mode,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        write_stdout_line(&format!(
            "{prefix}{}: design for #{}",
            res.action, res.product
        ))?;
        write_stdout_line(&format!(
            "Configured: {}; eligible: {}",
            if res.configured { "yes" } else { "no" },
            if res.eligibility == DesignEligibility::Eligible {
                "yes"
            } else {
                "no"
            }
        ))?;
        if !res.reasons.is_empty() {
            write_stdout_line(&format!("Reasons: {}", res.reasons.join("; ")))?;
        }
        Ok(())
    })?;

    Ok(match res.action {
        DesignAction::Refused => EXIT_FINDINGS,
        DesignAction::Failed | DesignAction::Uncertain => EXIT_USAGE_OR_ERROR,
        _ => EXIT_OK,
    })
}

#[derive(Debug, Args)]
pub(crate) struct IssueIntakeArgs {
    #[arg(value_name = "SOURCE_REPO")]
    repo: String,
    #[arg(value_name = "SOURCE_ISSUE")]
    issue: u64,
    #[arg(long, value_name = "OWNER/REPO")]
    destination: String,
    #[arg(long, value_name = "SLUG")]
    key: String,
    #[arg(long, value_name = "CLASS")]
    action: String,
    #[arg(long, value_name = "ISSUE")]
    existing: Option<u64>,
    #[arg(long, value_name = "TEXT")]
    title: Option<String>,
    #[arg(long, value_name = "PATH_OR_DASH")]
    body_file: Option<String>,
    #[arg(long = "type", value_name = "TYPE")]
    issue_type: Option<String>,
    #[arg(long = "label", value_name = "LABEL")]
    labels: Vec<String>,
    #[arg(long, value_name = "TITLE")]
    milestone: Option<String>,
    #[arg(long)]
    unmanaged: bool,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_issue_intake(
    rpc: RpcOptions<'_>,
    args: IssueIntakeArgs,
) -> Result<i32, CliError> {
    if args.issue == 0 {
        return Err(CliError::usage("source issue number must be positive"));
    }
    let action: AuthorityAction = parse_enum(&args.action, "--action")?;
    if action != AuthorityAction::OrganizationIssueIntake {
        return Err(CliError::usage(
            "issue-intake requires --action organization-issue-intake",
        ));
    }
    let target = if let Some(existing) = args.existing {
        if existing == 0
            || args.title.is_some()
            || args.body_file.is_some()
            || args.issue_type.is_some()
            || !args.labels.is_empty()
            || args.milestone.is_some()
            || args.unmanaged
        {
            return Err(CliError::usage(
                "--existing cannot be combined with creation fields",
            ));
        }
        IssueIntakeTarget::Existing { existing }
    } else {
        let title = args.title.ok_or_else(|| {
            CliError::usage("issue-intake requires --title <text> or --existing <n>")
        })?;
        let body_spec = args
            .body_file
            .as_deref()
            .ok_or_else(|| CliError::usage("issue-intake requires --body-file <path|->"))?;
        let body = read_body_file(body_spec, "--body-file")?;
        IssueIntakeTarget::Create {
            title,
            body,
            issue_type: args.issue_type,
            labels: args.labels,
            milestone: args.milestone,
            tracker: if args.unmanaged {
                TrackerKind::Unmanaged
            } else {
                TrackerKind::Managed
            },
        }
    };

    let res: IssueIntakeResult = call_tracker(
        rpc,
        "tracker.issue_intake",
        &IssueIntakeParams {
            repo: args.repo,
            subject: args.issue,
            destination: args.destination,
            key: args.key,
            action,
            target,
            dry_run: args.dry_run,
        },
    )?;

    emit_result(rpc.json, &res, || {
        let prefix = if res.dry_run { "Preview: " } else { "" };
        let dest_ref = match res.issue {
            Some(n) => format!("{}#{n}", res.destination),
            None => res.destination.clone(),
        };
        write_stdout_line(&format!(
            "{prefix}{}: {}#{} -> {dest_ref}",
            res.action, res.source_repo, res.source_issue
        ))?;
        write_stdout_line(&format!("Dependency confirmed: {}", res.link_confirmed))?;
        if !res.reasons.is_empty() {
            write_stdout_line(&res.reasons.join("; "))?;
        }
        Ok(())
    })?;

    Ok(res.exit_code)
}
