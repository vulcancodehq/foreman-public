//! Synchronous CLI subcommands for founder-only governance, authority, alerts,
//! founder notices, founder approvals, capacity, quotas, route exhaustion, and findings.
//!
//! Strictly zero-Tokio.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use clap::{ArgGroup, Args, Subcommand};
use foreman_ipc::cli::{CliError, emit_json_or, emit_result, write_stdout_line};
use foreman_ipc::{TrustedFileError, read_regular_file_bounded};
use foreman_protocol::admin::{FounderNoticeAckParams, FounderNoticeAckResult};
use foreman_protocol::rpc::{NoticeAckParams, NoticeAckResult};
use foreman_protocol::{
    AlertChannel, AlertCheckParams, AlertDeliveredParams, AlertListParams, AlertListResult,
    AlertRecordParams, AlertResult, ApprovalAction, ApprovalKind, AuthorityAction,
    AuthorityCheckParams, AuthorityCheckResult, AuthorityDecisionKind, AuthorityGrantParams,
    AuthorityMutationResult, AuthorityReadinessParams, AuthorityReadinessProfile,
    AuthorityReadinessResult, AuthorityRevokeParams, AuthorityRole, AuthorityRoleClearParams,
    AuthorityRoleSetParams, AuthorityShowParams, AuthorityShowResult, AuthorityUpdateParams,
    CapacityClearParams, CapacityClearResult, CapacityClearRole, CapacityStatusParams,
    CapacityStatusResult, EXIT_FINDINGS, EXIT_OK, FindingAction, FindingAddParams,
    FindingAddResult, FindingListParams, FindingListResult, FounderApprovalIdParams,
    FounderApprovalListParams, FounderApprovalListResult, FounderApprovalRequestParams,
    FounderApprovalResult, FounderNoticeAction, FounderNoticeCause, FounderNoticeListParams,
    FounderNoticeListResult, FounderNoticeRecordParams, FounderNoticeRecordResult, RepoQuotaParams,
    RepoQuotaView, RouteExhaustionReportParams, RouteExhaustionView, StagingReason,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::RpcOptions;

/// Maximum UTF-8 bytes read locally from `--message-file` (1 MiB).
const MAX_MESSAGE_FILE_BYTES: usize = 1024 * 1024;

fn call_typed<P: Serialize, R: DeserializeOwned>(
    rpc: RpcOptions<'_>,
    op: &str,
    params: &P,
) -> Result<R, CliError> {
    let raw = rpc.call_unary(op, params)?;
    serde_json::from_value(raw)
        .map_err(|e| CliError::runtime(format!("invalid {op} response: {e}")))
}

fn parse_enum<T: FromStr>(raw: &str, flag: &str) -> Result<T, CliError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(raw).map_err(|e| CliError::usage(format!("invalid {flag}: {e}")))
}

fn parse_enum_vec<T: FromStr>(items: &[String], flag: &str) -> Result<Vec<T>, CliError>
where
    T::Err: std::fmt::Display,
{
    items.iter().map(|s| parse_enum(s, flag)).collect()
}

fn read_bounded_utf8_file(path: &Path, flag: &str) -> Result<String, CliError> {
    let buf = read_regular_file_bounded(path, MAX_MESSAGE_FILE_BYTES).map_err(|err| match err {
        TrustedFileError::InvalidSize { .. }
        | TrustedFileError::NotRegularFile { .. }
        | TrustedFileError::UnsafePath { .. } => CliError::usage(format!("{flag}: {err}")),
        other => CliError::runtime(format!("failed to read {flag}: {other}")),
    })?;
    String::from_utf8(buf)
        .map_err(|_| CliError::usage(format!("{flag} {} is not valid UTF-8", path.display())))
}

fn emit_authority_mutation(
    rpc: RpcOptions<'_>,
    res: &AuthorityMutationResult,
) -> Result<i32, CliError> {
    emit_json_or(rpc.json, res, || {
        format!(
            "{}{} revision={}",
            if res.dry_run { "Preview: " } else { "" },
            res.status,
            res.revision
        )
    })
}

#[derive(Debug, Args)]
pub(crate) struct AuthorityArgs {
    #[command(subcommand)]
    command: AuthorityCommand,
}

#[derive(Debug, Subcommand)]
enum AuthorityCommand {
    Show {
        #[arg(value_name = "REPO")]
        repo: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Role {
        #[command(subcommand)]
        command: AuthorityRoleCommand,
    },
    Readiness(AuthorityReadinessArgs),
    Check(AuthorityCheckArgs),
    Grant(AuthorityGrantArgs),
    Update(AuthorityUpdateArgs),
    Revoke(AuthorityRevokeArgs),
}

#[derive(Debug, Subcommand)]
enum AuthorityRoleCommand {
    Set {
        #[arg(value_name = "SCOPE")]
        scope: String,
        #[arg(value_name = "ROLE")]
        role: String,
        #[arg(long, value_name = "DATE_OR_DATETIME")]
        expires: Option<String>,
        #[arg(long, value_name = "N")]
        retry_cap: Option<u32>,
        #[arg(long, value_name = "REV")]
        expect_revision: Option<i64>,
        #[arg(long)]
        dry_run: bool,
    },
    Clear {
        #[arg(value_name = "SCOPE")]
        scope: String,
        #[arg(long, value_name = "REV")]
        expect_revision: Option<i64>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
struct AuthorityReadinessArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "PROFILE")]
    profile: String,
    #[arg(long = "subject", value_name = "ISSUE")]
    subjects: Vec<u64>,
}

#[derive(Debug, Args)]
struct AuthorityCheckArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "CLASS")]
    action: String,
    #[arg(long, value_name = "ISSUE")]
    subject: Option<u64>,
    #[arg(long, value_name = "REPO")]
    destination: Option<String>,
    #[arg(long, value_name = "NAME")]
    environment: Option<String>,
    #[arg(long, value_name = "NAME")]
    workload: Option<String>,
    #[arg(long, value_name = "REASON")]
    staging_reason: Option<String>,
}

#[derive(Debug, Args)]
struct AuthorityGrantArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "ID")]
    id: String,
    #[arg(long = "allow", required = true, value_name = "CLASS")]
    allow: Vec<String>,
    #[arg(long, value_name = "DATE_OR_DATETIME")]
    expires: String,
    #[arg(long = "subject", value_name = "ISSUE")]
    subjects: Vec<u64>,
    #[arg(long, value_name = "N")]
    retry_allowance: Option<u32>,
    #[arg(long, value_name = "ORG")]
    intake_org: Option<String>,
    #[arg(long, value_name = "NAME")]
    environment: Option<String>,
    #[arg(long, value_name = "NAME")]
    workload: Option<String>,
    #[arg(long = "staging-reason", value_name = "REASON")]
    staging_reasons: Vec<String>,
    #[arg(long, value_name = "REV")]
    expect_revision: Option<i64>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct AuthorityUpdateArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "ID")]
    id: String,
    #[arg(long, value_name = "REV")]
    expect_revision: i64,
    #[arg(long = "allow", value_name = "CLASS")]
    allow: Vec<String>,
    #[arg(long = "add-allow", value_name = "CLASS")]
    add_allow: Vec<String>,
    #[arg(long, value_name = "DATE_OR_DATETIME")]
    expires: Option<String>,
    #[arg(long = "subject", value_name = "ISSUE")]
    subjects: Vec<u64>,
    #[arg(long)]
    no_goal: bool,
    #[arg(long, value_name = "N")]
    retry_allowance: Option<u32>,
    #[arg(long, value_name = "ORG")]
    intake_org: Option<String>,
    #[arg(long, value_name = "NAME")]
    environment: Option<String>,
    #[arg(long, value_name = "NAME")]
    workload: Option<String>,
    #[arg(long = "staging-reason", value_name = "REASON")]
    staging_reasons: Vec<String>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct AuthorityRevokeArgs {
    #[arg(value_name = "REPO")]
    repo: String,
    #[arg(long, value_name = "ID")]
    id: String,
    #[arg(long, value_name = "REV")]
    expect_revision: Option<i64>,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_authority(rpc: RpcOptions<'_>, args: AuthorityArgs) -> Result<i32, CliError> {
    match args.command {
        AuthorityCommand::Show { repo, all } => {
            let res: AuthorityShowResult = call_typed(
                rpc,
                "authority.show",
                &AuthorityShowParams {
                    repo,
                    include_inactive: all,
                },
            )?;
            emit_json_or(rpc.json, &res, || {
                format!(
                    "authority revision={} roles={} grants={}",
                    res.revision,
                    res.roles.len(),
                    res.grants.len()
                )
            })
        }
        AuthorityCommand::Role { command } => match command {
            AuthorityRoleCommand::Set {
                scope,
                role,
                expires,
                retry_cap,
                expect_revision,
                dry_run,
            } => {
                let res: AuthorityMutationResult = call_typed(
                    rpc,
                    "authority.role.set",
                    &AuthorityRoleSetParams {
                        scope,
                        role: parse_enum::<AuthorityRole>(&role, "role")?,
                        actor: None,
                        expires_at: expires,
                        retry_cap,
                        expect_revision,
                        dry_run,
                    },
                )?;
                emit_authority_mutation(rpc, &res)
            }
            AuthorityRoleCommand::Clear {
                scope,
                expect_revision,
                dry_run,
            } => {
                let res: AuthorityMutationResult = call_typed(
                    rpc,
                    "authority.role.clear",
                    &AuthorityRoleClearParams {
                        scope,
                        expect_revision,
                        dry_run,
                    },
                )?;
                emit_authority_mutation(rpc, &res)
            }
        },
        AuthorityCommand::Readiness(args) => run_authority_readiness(rpc, args),
        AuthorityCommand::Check(args) => run_authority_check(rpc, args),
        AuthorityCommand::Grant(args) => run_authority_grant(rpc, args),
        AuthorityCommand::Update(args) => run_authority_update(rpc, args),
        AuthorityCommand::Revoke(args) => run_authority_revoke(rpc, args),
    }
}

fn run_authority_readiness(
    rpc: RpcOptions<'_>,
    args: AuthorityReadinessArgs,
) -> Result<i32, CliError> {
    let AuthorityReadinessArgs {
        repo,
        profile,
        subjects,
    } = args;
    let profile: AuthorityReadinessProfile = parse_enum(&profile, "--profile")?;
    let res: AuthorityReadinessResult = call_typed(
        rpc,
        "authority.readiness",
        &AuthorityReadinessParams {
            repo,
            profile,
            subjects,
        },
    )?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "authority readiness {} ({}): {}",
            res.repo,
            res.profile,
            if res.ready { "ready" } else { "uncovered" }
        ))
    })?;
    Ok(if res.ready { EXIT_OK } else { EXIT_FINDINGS })
}

fn run_authority_check(rpc: RpcOptions<'_>, args: AuthorityCheckArgs) -> Result<i32, CliError> {
    let AuthorityCheckArgs {
        repo,
        action,
        subject,
        destination,
        environment,
        workload,
        staging_reason,
    } = args;
    let res: AuthorityCheckResult = call_typed(
        rpc,
        "authority.check",
        &AuthorityCheckParams {
            repo,
            action: parse_enum::<AuthorityAction>(&action, "--action")?,
            subject,
            destination,
            environment,
            workload,
            staging_reason: staging_reason
                .as_deref()
                .map(|r| parse_enum::<StagingReason>(r, "--staging-reason"))
                .transpose()?,
        },
    )?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "{}: {} {}",
            res.decision,
            res.repo,
            res.action.as_str()
        ))
    })?;
    Ok(if res.decision == AuthorityDecisionKind::Allow {
        EXIT_OK
    } else {
        EXIT_FINDINGS
    })
}

fn run_authority_grant(rpc: RpcOptions<'_>, args: AuthorityGrantArgs) -> Result<i32, CliError> {
    let AuthorityGrantArgs {
        repo,
        id,
        allow,
        expires,
        subjects,
        retry_allowance,
        intake_org,
        environment,
        workload,
        staging_reasons,
        expect_revision,
        dry_run,
    } = args;
    let res: AuthorityMutationResult = call_typed(
        rpc,
        "authority.grant",
        &AuthorityGrantParams {
            repo,
            id,
            allow: parse_enum_vec(&allow, "--allow")?,
            expires,
            actor: None,
            subjects,
            retry_allowance,
            intake_org,
            environment,
            workload,
            staging_reasons: parse_enum_vec(&staging_reasons, "--staging-reason")?,
            expect_revision,
            dry_run,
        },
    )?;
    emit_authority_mutation(rpc, &res)
}

fn run_authority_update(rpc: RpcOptions<'_>, args: AuthorityUpdateArgs) -> Result<i32, CliError> {
    let AuthorityUpdateArgs {
        repo,
        id,
        expect_revision,
        allow,
        add_allow,
        expires,
        subjects,
        no_goal,
        retry_allowance,
        intake_org,
        environment,
        workload,
        staging_reasons,
        dry_run,
    } = args;
    let allow = (!allow.is_empty())
        .then(|| parse_enum_vec(&allow, "--allow"))
        .transpose()?;
    let staging_reasons = (!staging_reasons.is_empty())
        .then(|| parse_enum_vec(&staging_reasons, "--staging-reason"))
        .transpose()?;
    let res: AuthorityMutationResult = call_typed(
        rpc,
        "authority.update",
        &AuthorityUpdateParams {
            repo,
            id,
            expect_revision,
            allow,
            add_allow: parse_enum_vec(&add_allow, "--add-allow")?,
            expires,
            subjects: (!subjects.is_empty()).then_some(subjects),
            no_goal,
            retry_allowance,
            intake_org,
            environment,
            workload,
            staging_reasons,
            dry_run,
        },
    )?;
    emit_authority_mutation(rpc, &res)
}

fn run_authority_revoke(rpc: RpcOptions<'_>, args: AuthorityRevokeArgs) -> Result<i32, CliError> {
    let AuthorityRevokeArgs {
        repo,
        id,
        expect_revision,
        dry_run,
    } = args;
    let res: AuthorityMutationResult = call_typed(
        rpc,
        "authority.revoke",
        &AuthorityRevokeParams {
            repo,
            id,
            expect_revision,
            dry_run,
        },
    )?;
    emit_authority_mutation(rpc, &res)
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("alert_mode").args(["message", "message_file", "check", "delivered", "list"])))]
pub(crate) struct AlertArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "KEY")]
    key: Option<String>,
    #[arg(long, value_name = "TEXT")]
    message: Option<String>,
    #[arg(long, value_name = "PATH")]
    message_file: Option<PathBuf>,
    #[arg(long)]
    check: bool,
    #[arg(long, value_name = "CHANNEL")]
    delivered: Option<String>,
    #[command(flatten)]
    listing: AlertListing,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct AlertListing {
    #[arg(long, conflicts_with = "key")]
    list: bool,
    #[arg(long)]
    all: bool,
}

pub(crate) fn run_alert(rpc: RpcOptions<'_>, args: AlertArgs) -> Result<i32, CliError> {
    if args.listing.list {
        let res: AlertListResult = call_typed(
            rpc,
            "alert.list",
            &AlertListParams {
                repo: args.repo,
                include_resolved: args.listing.all,
            },
        )?;
        return emit_json_or(rpc.json, &res, || format!("alerts: {}", res.alerts.len()));
    }
    let repo = args
        .repo
        .ok_or_else(|| CliError::usage("alert requires <owner/repo>"))?;
    let key = args
        .key
        .ok_or_else(|| CliError::usage("alert requires --key <key>"))?;
    let res: AlertResult = if args.check {
        call_typed(rpc, "alert.check", &AlertCheckParams { repo, key })?
    } else if let Some(chan_raw) = args.delivered {
        call_typed(
            rpc,
            "alert.delivered",
            &AlertDeliveredParams {
                repo,
                key,
                channel: parse_enum::<AlertChannel>(&chan_raw, "--delivered")?,
                dry_run: args.dry_run,
            },
        )?
    } else {
        let message = match (args.message, args.message_file) {
            (Some(msg), None) => msg,
            (None, Some(path)) => read_bounded_utf8_file(&path, "--message-file")?,
            _ => {
                return Err(CliError::usage(
                    "alert requires --message, --message-file, --check, --delivered, or --list",
                ));
            }
        };
        call_typed(
            rpc,
            "alert.record",
            &AlertRecordParams {
                repo,
                key,
                message,
                channel: None,
                dry_run: args.dry_run,
            },
        )?
    };
    emit_json_or(rpc.json, &res, || {
        format!(
            "{}{}: {}",
            if res.dry_run { "Preview: " } else { "" },
            res.action,
            res.reason.as_deref().unwrap_or(&res.key)
        )
    })
}

#[derive(Debug, Args)]
pub(crate) struct FounderNoticeArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "CAUSE")]
    cause: Option<String>,
    #[arg(long, value_name = "TEXT")]
    message: Option<String>,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long, value_name = "N")]
    issue: Option<u64>,
    #[arg(long, value_name = "N")]
    pr: Option<u64>,
    #[arg(long, value_name = "SHA")]
    head: Option<String>,
    #[arg(long, value_name = "TEXT")]
    subject: Option<String>,
    #[arg(long, value_name = "NOTICE_ID", conflicts_with_all = [
        "repo", "list", "all", "cause", "message", "action", "issue", "pr", "head", "subject"
    ])]
    ack: Option<String>,
    #[arg(long, conflicts_with_all = ["cause", "message", "action", "issue", "pr", "head", "subject", "dry_run"])]
    list: bool,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_founder_notice(
    rpc: RpcOptions<'_>,
    args: FounderNoticeArgs,
) -> Result<i32, CliError> {
    if let Some(notice_id) = args.ack {
        if notice_id.trim().is_empty() {
            return Err(CliError::usage("--ack requires a non-blank notice ID"));
        }
        let res: FounderNoticeAckResult = call_typed(
            rpc,
            "founder_notice.ack",
            &FounderNoticeAckParams {
                notice_id,
                dry_run: args.dry_run,
            },
        )?;
        return emit_json_or(rpc.json, &res, || {
            let action = match (res.dry_run, res.acknowledged) {
                (true, true) => "Would acknowledge",
                (false, true) => "Acknowledged",
                (_, false) => "No open founder notice for",
            };
            format!("{action} {}", res.notice_id)
        });
    }
    if args.list {
        let res: FounderNoticeListResult = call_typed(
            rpc,
            "founder_notice.list",
            &FounderNoticeListParams {
                repo: args.repo,
                include_acknowledged: args.all,
            },
        )?;
        return emit_json_or(rpc.json, &res, || {
            format!("founder notices: {}", res.notices.len())
        });
    }
    let repo = args
        .repo
        .ok_or_else(|| CliError::usage("founder-notice requires <owner/repo>"))?;
    let cause = parse_enum::<FounderNoticeCause>(
        &args
            .cause
            .ok_or_else(|| CliError::usage("founder-notice requires --cause <cause>"))?,
        "--cause",
    )?;
    let message = args
        .message
        .ok_or_else(|| CliError::usage("founder-notice requires --message <text>"))?;
    let action = args
        .action
        .as_deref()
        .map(|a| parse_enum::<AuthorityAction>(a, "--action"))
        .transpose()?;
    let res: FounderNoticeRecordResult = call_typed(
        rpc,
        "founder_notice.record",
        &FounderNoticeRecordParams {
            repo,
            cause,
            message,
            action,
            issue: args.issue,
            pr: args.pr,
            head: args.head,
            subject: args.subject,
            dry_run: args.dry_run,
        },
    )?;
    emit_founder_notice(rpc, &res)
}

pub(crate) fn run_notice_ack(
    rpc: RpcOptions<'_>,
    notice_id: String,
    dry_run: bool,
) -> Result<i32, CliError> {
    if notice_id.trim().is_empty() {
        return Err(CliError::usage("--ack requires a non-blank notice ID"));
    }
    let result: NoticeAckResult =
        call_typed(rpc, "notice.ack", &NoticeAckParams { notice_id, dry_run })?;
    emit_json_or(rpc.json, &result, || {
        let action = match (result.dry_run, result.acknowledged) {
            (true, true) => "Would acknowledge",
            (false, true) => "Acknowledged",
            (_, false) => "No open notice for",
        };
        format!("{action} {}", result.notice_id)
    })
}

fn emit_founder_notice(
    rpc: RpcOptions<'_>,
    res: &FounderNoticeRecordResult,
) -> Result<i32, CliError> {
    emit_result(rpc.json, res, || {
        write_stdout_line(&format!(
            "{}{}: {}",
            if res.dry_run { "Preview: " } else { "" },
            res.action,
            res.reason
                .as_deref()
                .or_else(|| res.notice.as_ref().map(|n| n.cause.as_str()))
                .unwrap_or("")
        ))
    })?;
    Ok(if res.action == FounderNoticeAction::Refused {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("approval_mode").args(["request", "check", "attempted", "delivered", "authorize", "execute", "list"])))]
pub(crate) struct FounderApprovalArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long)]
    request: bool,
    #[arg(long, value_name = "CLASS")]
    action: Option<String>,
    #[arg(long, value_name = "KIND")]
    kind: Option<String>,
    #[arg(long, value_name = "N")]
    pr: Option<u64>,
    #[arg(long, value_name = "N")]
    issue: Option<u64>,
    #[arg(long, value_name = "SHA")]
    head: Option<String>,
    #[arg(long, value_name = "JSON_ARGV")]
    command: Option<String>,
    #[arg(long, value_name = "ID")]
    check: Option<String>,
    #[arg(long, value_name = "ID")]
    attempted: Option<String>,
    #[arg(long, value_name = "ID")]
    delivered: Option<String>,
    #[arg(long, value_name = "ID")]
    authorize: Option<String>,
    #[arg(long, value_name = "ID")]
    execute: Option<String>,
    #[arg(long, conflicts_with_all = ["action", "kind", "head", "command", "dry_run"])]
    list: bool,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_founder_approval(
    rpc: RpcOptions<'_>,
    mut args: FounderApprovalArgs,
) -> Result<i32, CliError> {
    if args.list {
        let res: FounderApprovalListResult = call_typed(
            rpc,
            "founder_approval.list",
            &FounderApprovalListParams {
                repo: args.repo,
                issue: args.issue,
                pr: args.pr,
            },
        )?;
        return emit_json_or(rpc.json, &res, || {
            format!("founder approvals: {}", res.approvals.len())
        });
    }
    let repo = args
        .repo
        .take()
        .ok_or_else(|| CliError::usage("founder-approval requires <owner/repo>"))?;

    let res = if args.request {
        request_approval(rpc, repo, args)?
    } else {
        approval_lifecycle(rpc, repo, args)?
    };
    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "{}{}: {}",
            if res.dry_run { "Preview: " } else { "" },
            res.action,
            res.reason
                .as_deref()
                .or_else(|| res.request.as_ref().map(|r| r.id.as_str()))
                .unwrap_or("")
        ))
    })?;
    Ok(if res.action == ApprovalAction::Refused {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

fn request_approval(
    rpc: RpcOptions<'_>,
    repo: String,
    args: FounderApprovalArgs,
) -> Result<FounderApprovalResult, CliError> {
    let action = parse_enum::<AuthorityAction>(
        &args
            .action
            .ok_or_else(|| CliError::usage("--request requires --action <class>"))?,
        "--action",
    )?;
    let kind = parse_enum::<ApprovalKind>(
        &args
            .kind
            .ok_or_else(|| CliError::usage("--request requires --kind <kind>"))?,
        "--kind",
    )?;
    let command = args
        .command
        .as_deref()
        .map(|raw| {
            serde_json::from_str::<Vec<String>>(raw)
                .map_err(|e| CliError::usage(format!("invalid --command JSON argv: {e}")))
        })
        .transpose()?;
    call_typed(
        rpc,
        "founder_approval.request",
        &FounderApprovalRequestParams {
            repo,
            action,
            kind,
            issue: args.issue,
            pr: args.pr,
            head: args.head,
            command,
            dry_run: args.dry_run,
        },
    )
}

fn approval_lifecycle(
    rpc: RpcOptions<'_>,
    repo: String,
    args: FounderApprovalArgs,
) -> Result<FounderApprovalResult, CliError> {
    if args.action.is_some()
        || args.kind.is_some()
        || args.pr.is_some()
        || args.issue.is_some()
        || args.head.is_some()
        || args.command.is_some()
    {
        return Err(CliError::usage(
            "approval lifecycle mode accepts only a request id and optional --dry-run",
        ));
    }
    let (op, id) = [
        ("founder_approval.check", args.check),
        ("founder_approval.attempted", args.attempted),
        ("founder_approval.delivered", args.delivered),
        ("founder_approval.authorize", args.authorize),
        ("founder_approval.execute", args.execute),
    ]
    .into_iter()
    .find_map(|(op, opt)| opt.map(|id| (op, id)))
    .ok_or_else(|| CliError::usage("founder-approval requires exactly one mode (--request/--check/--attempted/--delivered/--authorize/--execute/--list)"))?;
    call_typed(
        rpc,
        op,
        &FounderApprovalIdParams {
            repo,
            id,
            dry_run: args.dry_run,
        },
    )
}

#[derive(Debug, Args)]
pub(crate) struct CapacityArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
}

pub(crate) fn run_capacity(rpc: RpcOptions<'_>, args: CapacityArgs) -> Result<i32, CliError> {
    let res: CapacityStatusResult = call_typed(
        rpc,
        "capacity.status",
        &CapacityStatusParams { repo: args.repo },
    )?;
    emit_json_or(rpc.json, &res, || {
        format!(
            "capacity: lanes={}/{} coding={}/{} builds={}/{} pressure={} exhausted_routes={} quotas={}",
            res.governor.active_lanes,
            res.governor.max_lanes,
            res.governor.active_coding_lanes,
            res.governor.max_active_coding,
            res.governor.build_slots.active_count,
            res.governor.build_slots.max_slots,
            res.governor.pressure.level,
            res.route_exhaustions.len(),
            res.quotas.len(),
        )
    })
}

#[derive(Debug, Args)]
pub(crate) struct CapacityClearArgs {
    #[arg(long, value_name = "NAME")]
    route: String,
    #[arg(long, value_name = "ROLE")]
    role: Option<String>,
    #[arg(long)]
    founder: bool,
    #[arg(long)]
    dry_run: bool,
}

pub(crate) fn run_capacity_clear(
    rpc: RpcOptions<'_>,
    args: CapacityClearArgs,
) -> Result<i32, CliError> {
    if !args.founder {
        return Err(CliError::usage(
            "capacity-clear requires --founder authority flag",
        ));
    }
    let role = args
        .role
        .as_deref()
        .map(|r| parse_enum::<CapacityClearRole>(r, "--role"))
        .transpose()?;
    let res: CapacityClearResult = call_typed(
        rpc,
        "capacity.clear",
        &CapacityClearParams {
            route: args.route,
            role,
            founder: args.founder,
            dry_run: args.dry_run,
        },
    )?;
    emit_json_or(rpc.json, &res, || {
        format!(
            "{}{}: {} ({})",
            if res.dry_run { "Preview: " } else { "" },
            res.route,
            if res.cleared { "cleared" } else { "no mark" },
            res.cleared_count
        )
    })
}

#[derive(Debug, Args)]
pub(crate) struct QuotaArgs {
    #[command(subcommand)]
    command: QuotaCommand,
}

#[derive(Debug, Subcommand)]
enum QuotaCommand {
    Set {
        #[arg(value_name = "REPO")]
        repo: String,
        #[arg(long, value_name = "N")]
        max_lanes: Option<u32>,
        #[arg(long, value_name = "N")]
        max_builds: Option<u32>,
        #[arg(long, value_name = "N")]
        weight: Option<u32>,
    },
    List,
}

pub(crate) fn run_quota(rpc: RpcOptions<'_>, args: QuotaArgs) -> Result<i32, CliError> {
    match args.command {
        QuotaCommand::Set {
            repo,
            max_lanes,
            max_builds,
            weight,
        } => {
            let view: RepoQuotaView = call_typed(
                rpc,
                "quota.set",
                &RepoQuotaParams {
                    repo,
                    max_lanes,
                    max_builds,
                    weight,
                },
            )?;
            emit_json_or(rpc.json, &view, || {
                format!(
                    "quota {}: max_lanes={:?} max_builds={:?} weight={}",
                    view.repo, view.max_lanes, view.max_builds, view.weight
                )
            })
        }
        QuotaCommand::List => {
            let raw = rpc.call_unary("quota.list", &json!({}))?;
            emit_json_or(rpc.json, &raw, || {
                let count = raw
                    .get("quotas")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                format!("quotas: {count}")
            })
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct RouteExhaustArgs {
    #[arg(long, value_name = "NAME")]
    route: String,
    #[arg(long, value_name = "REASON")]
    reason: String,
    #[arg(long, value_name = "SECS")]
    retry_after_secs: u64,
}

pub(crate) fn run_route_exhaust(
    rpc: RpcOptions<'_>,
    args: RouteExhaustArgs,
) -> Result<i32, CliError> {
    let view: RouteExhaustionView = call_typed(
        rpc,
        "route.exhaust",
        &RouteExhaustionReportParams {
            route: args.route,
            reason: args.reason,
            retry_after_secs: args.retry_after_secs,
        },
    )?;
    emit_json_or(rpc.json, &view, || {
        format!(
            "route {} exhausted: {} (reset_at={:?})",
            view.route, view.reason, view.reset_at
        )
    })
}

#[derive(Debug, Args)]
pub(crate) struct FindingArgs {
    #[arg(value_name = "REPO")]
    repo: Option<String>,
    #[arg(long, value_name = "N")]
    issue: Option<u64>,
    #[arg(long, value_name = "CATEGORY")]
    category: Option<String>,
    #[arg(long = "text", alias = "message", value_name = "TEXT")]
    message: Option<String>,
    #[arg(long)]
    list: bool,
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
}

pub(crate) fn run_finding(rpc: RpcOptions<'_>, args: FindingArgs) -> Result<i32, CliError> {
    if args.list {
        if args.message.is_some() || args.category.is_some() {
            return Err(CliError::usage(
                "--list cannot be combined with --text/--message or --category",
            ));
        }
        let res: FindingListResult = call_typed(
            rpc,
            "finding.list",
            &FindingListParams {
                repo: args.repo,
                issue: args.issue,
                limit: args.limit,
            },
        )?;
        return emit_json_or(rpc.json, &res, || {
            format!("findings: {}", res.findings.len())
        });
    }
    let repo = args
        .repo
        .ok_or_else(|| CliError::usage("finding requires <owner/repo>"))?;
    let message = args
        .message
        .ok_or_else(|| CliError::usage("finding requires --text <text> (or --list)"))?;
    let res: FindingAddResult = call_typed(
        rpc,
        "finding.add",
        &FindingAddParams {
            repo,
            issue: args.issue,
            category: args.category,
            message,
        },
    )?;
    emit_result(rpc.json, &res, || {
        write_stdout_line(&match res.action {
            FindingAction::Recorded => format!(
                "{}: recorded finding: {}",
                res.finding
                    .as_ref()
                    .and_then(|f| f.issue)
                    .map_or_else(|| res.repo.clone(), |n| format!("#{n}")),
                res.finding.as_ref().map_or("", |f| f.message.as_str())
            ),
            FindingAction::Refused => format!("refused: {}", res.reasons.join("; ")),
        })
    })?;
    Ok(if res.action == FindingAction::Refused {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}
