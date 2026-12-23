mod merge_plan;

pub(crate) use merge_plan::{MergePlanArgs, run_merge_plan};

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{ArgGroup, Args, ValueEnum};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, FOREMAN_LANE_CAP_ENV};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};

use crate::rpc_client::{
    DEFAULT_RPC_TIMEOUT, RpcClientError, SocketKind, connect_daemon, map_rpc_error, trim_secret,
};
use crate::{
    CliError, GlobalRpcConfig, JsonView, emit_json_or, read_bounded_utf8, validate_git_ref,
    validate_id, validate_inline_text, validate_repo_pr, validate_sha40,
};

pub const EXIT_STALE_PR: i32 = 3;
pub const MAX_INLINE_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15 * 60 * 1000;
const WAIT_SOCKET_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliReviewScope {
    Full,
    #[value(name = "follow-up", alias = "follow_up")]
    FollowUp,
    #[value(name = "new-loop", alias = "new_loop")]
    NewLoop,
    Rebase,
    #[value(name = "ci-fix", alias = "ci_fix")]
    CiFix,
}

impl CliReviewScope {
    const fn wire_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::FollowUp => "follow_up",
            Self::NewLoop => "new_loop",
            Self::Rebase => "rebase",
            Self::CiFix => "ci_fix",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliDisposition {
    Accepted,
    Disputed,
    Fixed,
    Deferred,
    Fix,
    Discuss,
    Withdrawn,
    Maintained,
    Resolved,
}

impl CliDisposition {
    const fn wire_str(self) -> &'static str {
        match self {
            Self::Accepted | Self::Fix => "fix",
            Self::Disputed | Self::Discuss => "discuss",
            Self::Fixed | Self::Resolved => "resolved",
            Self::Deferred | Self::Maintained => "maintained",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Debug, Args)]
pub struct ReviewArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "PR")]
    pub pr: u64,
    #[arg(long, value_name = "SHA")]
    pub head: String,
    #[arg(long, value_name = "SHA")]
    pub base: String,
    #[arg(long, value_name = "REF")]
    pub base_ref: String,
    #[arg(long, value_enum, default_value = "full")]
    pub scope: CliReviewScope,
    #[arg(long, value_name = "ID")]
    pub loop_id: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub notes: Option<String>,
    #[arg(long, value_name = "NAME")]
    pub failed_check: Option<String>,
    #[arg(long, value_name = "PATH|-")]
    pub context_file: Option<PathBuf>,
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Args)]
pub struct JobArgs {
    #[arg(long, value_name = "JOB_ID")]
    pub job: String,
}

#[derive(Debug, Args)]
pub struct FindingTargetArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "PR")]
    pub pr: u64,
    #[arg(long, value_name = "ID")]
    pub loop_id: String,
    #[arg(long, value_name = "ROUND")]
    pub round: u32,
    #[arg(long, value_name = "FINDING_ID")]
    pub finding: String,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("respond_body").required(true).args(["response", "input"])))]
pub struct RespondArgs {
    #[command(flatten)]
    pub target: FindingTargetArgs,
    #[arg(long, value_name = "TEXT")]
    pub response: Option<String>,
    #[arg(long, value_name = "PATH|-")]
    pub input: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub disposition: Option<CliDisposition>,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("discuss_body").required(true).args(["message", "input"])))]
pub struct DiscussArgs {
    #[command(flatten)]
    pub target: FindingTargetArgs,
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
    #[arg(long, value_name = "PATH|-")]
    pub input: Option<PathBuf>,
    #[arg(long, value_name = "PATH|-")]
    pub context_file: Option<PathBuf>,
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Args)]
pub struct CancelArgs {
    #[arg(long, value_name = "JOB_ID")]
    pub job: String,
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

fn insert_opt_str(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(s) = val {
        map.insert(key.to_owned(), Value::String(s.to_owned()));
    }
}

fn resolve_wait_timeout_ms(cfg: &GlobalRpcConfig<'_>) -> Result<Option<u64>, CliError> {
    match cfg.timeout.map(|timeout| timeout.as_millis() as u64) {
        None => Ok(None),
        Some(ms) if (1..=MAX_WAIT_TIMEOUT_MS).contains(&ms) => Ok(Some(ms)),
        Some(ms) => Err(CliError::usage(format!(
            "--timeout-ms for wait must be in 1..={MAX_WAIT_TIMEOUT_MS}, got {ms}"
        ))),
    }
}

fn validate_finding_target(t: &FindingTargetArgs) -> Result<(), CliError> {
    validate_repo_pr(&t.repo, t.pr)?;
    if t.round == 0 {
        return Err(CliError::usage("--round must be a positive integer"));
    }
    validate_id("--loop-id", &t.loop_id)?;
    validate_id("--finding", &t.finding)
}

fn resolve_inline_body(
    inline: Option<&str>,
    input_path: Option<&Path>,
    inline_flag: &str,
) -> Result<String, CliError> {
    let text = match (inline, input_path) {
        (Some(s), None) => {
            validate_inline_text(inline_flag, s, MAX_INLINE_TEXT_BYTES)?;
            s.to_owned()
        }
        (None, Some(path)) => read_bounded_utf8(path, MAX_INLINE_TEXT_BYTES, "--input")?,
        _ => {
            return Err(CliError::usage(format!(
                "provide either {inline_flag} <TEXT> or --input <PATH|->"
            )));
        }
    };
    if text.trim().is_empty() {
        return Err(CliError::usage(format!(
            "{inline_flag} text must not be empty"
        )));
    }
    Ok(text)
}

fn exec_wait(cfg: &GlobalRpcConfig<'_>, job_id: &str) -> Result<i32, CliError> {
    validate_id("--job", job_id)?;
    let wait_ms = resolve_wait_timeout_ms(cfg)?;
    let read_to = Duration::from_millis(wait_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS))
        .saturating_add(WAIT_SOCKET_GRACE);
    let mut params = job_params(job_id);
    if let Some(ms) = wait_ms {
        params.insert("timeout_ms".into(), json!(ms));
    }
    let capability = lane_capability();
    let params = with_capability(params, capability.as_ref());
    let kind = SocketKind::Reviewer;
    let result = connect_daemon(
        kind,
        cfg.socket_for(kind),
        Some(read_to),
        DEFAULT_RPC_TIMEOUT,
        false,
    )
    .and_then(|mut client| client.call("reviewer.wait", params))
    .map_err(|err| match err {
        RpcClientError::Daemon { code, message, .. } if code == "stale_pr" => {
            CliError::runtime_coded(
                format!("PR comparison stale: {message}"),
                Some(code),
                EXIT_STALE_PR,
            )
        }
        other => map_rpc_error(kind, other, capability.as_ref()),
    })?;
    render_job_result(&result, cfg.json)?;
    Ok(wait_result_exit_code(&result))
}

fn wait_result_exit_code(result: &Value) -> i32 {
    let state = result.get("state").and_then(Value::as_str);
    let err_code = result.get("error_code").and_then(Value::as_str);
    if state == Some("stale") || err_code == Some("stale_pr") {
        EXIT_STALE_PR
    } else if matches!(state, Some("failed" | "cancelled")) {
        EXIT_USAGE_OR_ERROR
    } else {
        EXIT_OK
    }
}

fn render_job_result(res: &Value, json_mode: bool) -> Result<i32, CliError> {
    emit_json_or(json_mode, res, || {
        let v = JsonView(res);
        format!(
            "job={} state={} verdict={} findings={}",
            v.str("job_id", "?"),
            v.str("state", "?"),
            v.str("verdict", "-"),
            v.arr_len("findings")
        )
    })
}

fn lane_capability() -> Option<SecretString> {
    trim_secret(std::env::var(FOREMAN_LANE_CAP_ENV).ok()?)
}

fn with_capability(mut params: Map<String, Value>, capability: Option<&SecretString>) -> Value {
    if let Some(capability) = capability {
        params.insert("capability".into(), json!(capability.expose_secret()));
    }
    Value::Object(params)
}

fn call_operation(
    cfg: &GlobalRpcConfig<'_>,
    op: &str,
    params: Map<String, Value>,
) -> Result<Value, CliError> {
    let capability = lane_capability();
    let params = with_capability(params, capability.as_ref());
    cfg.call_secret(SocketKind::Reviewer, op, params, capability.as_ref())
}

fn finish_queued_job(
    cfg: &GlobalRpcConfig<'_>,
    wait: bool,
    op: &str,
    res: Value,
    human: impl FnOnce(JsonView<'_>) -> String,
) -> Result<i32, CliError> {
    if wait {
        let j = res
            .get("job_id")
            .and_then(Value::as_str)
            .ok_or_else(|| CliError::runtime(format!("{op} missing `job_id`")))?;
        return exec_wait(cfg, j);
    }
    emit_json_or(cfg.json, &res, || human(JsonView(&res)))
}

fn job_params(job_id: &str) -> Map<String, Value> {
    Map::from_iter([("job_id".into(), json!(job_id))])
}

fn target_params(t: &FindingTargetArgs) -> Map<String, Value> {
    Map::from_iter([
        ("repo".into(), json!(t.repo)),
        ("pr".into(), json!(t.pr)),
        ("loop_id".into(), json!(t.loop_id)),
        ("round".into(), json!(t.round)),
        ("finding_id".into(), json!(t.finding)),
    ])
}

pub fn run_ping(cfg: &GlobalRpcConfig<'_>) -> Result<i32, CliError> {
    let res = cfg.call(SocketKind::Reviewer, "reviewer.ping", json!({}))?;
    emit_json_or(cfg.json, &res, || {
        let v = JsonView(&res);
        let summary = format!(
            "reviewer {} (backend={} model={})",
            v.str("status", "ok"),
            v.str("backend", "unknown"),
            v.str("model", "-")
        );
        match res.pointer("/roles_file/error").and_then(Value::as_str) {
            Some(error) => format!("{summary} — {error}"),
            None => summary,
        }
    })
}

pub fn run_review(cfg: &GlobalRpcConfig<'_>, args: &ReviewArgs) -> Result<i32, CliError> {
    validate_repo_pr(&args.repo, args.pr)?;
    let head_sha = validate_sha40("--head", &args.head)?;
    let base_sha = validate_sha40("--base", &args.base)?;
    validate_git_ref("--base-ref", &args.base_ref)?;
    if let Some(ref lid) = args.loop_id {
        validate_id("--loop-id", lid)?;
    }
    if let Some(ref notes) = args.notes {
        validate_inline_text("--notes", notes, MAX_INLINE_TEXT_BYTES)?;
    }
    if let Some(ref fc) = args.failed_check {
        validate_failed_check(fc)?;
    }
    let ctx = args
        .context_file
        .as_deref()
        .map(|p| read_bounded_utf8(p, MAX_INLINE_TEXT_BYTES, "--context-file"))
        .transpose()?;
    if args.wait {
        let _ = resolve_wait_timeout_ms(cfg)?;
    }

    let mut params = Map::from_iter([
        ("repo".into(), json!(args.repo)),
        ("pr".into(), json!(args.pr)),
        ("scope".into(), json!(args.scope.wire_str())),
        ("head_sha".into(), json!(head_sha)),
        ("base_sha".into(), json!(base_sha)),
        ("base_ref_name".into(), json!(args.base_ref)),
    ]);
    insert_opt_str(&mut params, "loop_id", args.loop_id.as_deref());
    insert_opt_str(&mut params, "notes", args.notes.as_deref());
    insert_opt_str(&mut params, "failed_check", args.failed_check.as_deref());
    insert_opt_str(&mut params, "context_text", ctx.as_deref());

    let res = call_operation(cfg, "reviewer.review", params).map_err(|mut err| {
        if let CliError::Runtime {
            code: Some(code),
            exit_code,
            ..
        } = &mut err
            && code == "stale_pr"
        {
            *exit_code = EXIT_STALE_PR;
        }
        err
    })?;
    finish_queued_job(cfg, args.wait, "reviewer.review", res, |v| {
        format!(
            "queued job={} loop={} round={}",
            v.str("job_id", "?"),
            v.str("loop_id", "?"),
            v.u64("round")
        )
    })
}

pub fn run_wait(cfg: &GlobalRpcConfig<'_>, args: &JobArgs) -> Result<i32, CliError> {
    exec_wait(cfg, &args.job)
}

pub fn run_status(cfg: &GlobalRpcConfig<'_>, args: &JobArgs) -> Result<i32, CliError> {
    validate_id("--job", &args.job)?;
    let res = call_operation(cfg, "reviewer.status", job_params(&args.job))?;
    emit_json_or(cfg.json, &res, || {
        let v = JsonView(&res);
        format!(
            "job={} state={} round={}",
            args.job,
            v.str("state", "?"),
            v.u64("round")
        )
    })
}

pub fn run_result(cfg: &GlobalRpcConfig<'_>, args: &JobArgs) -> Result<i32, CliError> {
    validate_id("--job", &args.job)?;
    let res = call_operation(cfg, "reviewer.result", job_params(&args.job))?;
    render_job_result(&res, cfg.json)
}

pub fn run_respond(cfg: &GlobalRpcConfig<'_>, args: &RespondArgs) -> Result<i32, CliError> {
    validate_finding_target(&args.target)?;
    let body = resolve_inline_body(
        args.response.as_deref(),
        args.input.as_deref(),
        "--response",
    )?;
    let mut params = target_params(&args.target);
    params.insert("response".into(), json!(body));
    insert_opt_str(
        &mut params,
        "disposition",
        args.disposition.map(CliDisposition::wire_str),
    );
    let res = call_operation(cfg, "reviewer.respond", params)?;
    emit_json_or(cfg.json, &res, || {
        let v = JsonView(&res);
        format!(
            "recorded discussion={} exchange={}",
            v.str("discussion_id", "?"),
            v.u64("exchange_index")
        )
    })
}

pub fn run_discuss(cfg: &GlobalRpcConfig<'_>, args: &DiscussArgs) -> Result<i32, CliError> {
    validate_finding_target(&args.target)?;
    if args.input.as_deref() == Some(Path::new("-"))
        && args.context_file.as_deref() == Some(Path::new("-"))
    {
        return Err(CliError::usage(
            "--input and --context-file cannot both read from stdin ('-')",
        ));
    }
    let msg = resolve_inline_body(args.message.as_deref(), args.input.as_deref(), "--message")?;
    let ctx = args
        .context_file
        .as_deref()
        .map(|p| read_bounded_utf8(p, MAX_INLINE_TEXT_BYTES, "--context-file"))
        .transpose()?;
    if args.wait {
        let _ = resolve_wait_timeout_ms(cfg)?;
    }
    let mut params = target_params(&args.target);
    params.insert("message".into(), json!(msg));
    insert_opt_str(&mut params, "context_text", ctx.as_deref());
    let res = call_operation(cfg, "reviewer.discuss", params)?;
    finish_queued_job(cfg, args.wait, "reviewer.discuss", res, |v| {
        format!("queued discuss job={}", v.str("job_id", "?"))
    })
}

pub fn run_cancel(cfg: &GlobalRpcConfig<'_>, args: &CancelArgs) -> Result<i32, CliError> {
    validate_id("--job", &args.job)?;
    let mut params = job_params(&args.job);
    if let Some(ref reason) = args.reason {
        validate_inline_text("--reason", reason, MAX_INLINE_TEXT_BYTES)?;
        params.insert("reason".into(), json!(reason));
    }
    let res = call_operation(cfg, "reviewer.cancel", params)?;
    emit_json_or(cfg.json, &res, || {
        format!(
            "cancel job={} state={}",
            args.job,
            JsonView(&res).str("state", "?")
        )
    })
}

fn validate_failed_check(value: &str) -> Result<(), CliError> {
    foreman_protocol::validate_failed_check(value).map_err(|err| {
        let msg = match err {
            foreman_protocol::FailedCheckError::TooLongOrMultiline => {
                "--failed-check must be a single-line bounded string"
            }
            foreman_protocol::FailedCheckError::Empty => "--failed-check must not be empty",
            foreman_protocol::FailedCheckError::VisualQaReserved => {
                "--failed-check must not be \"Visual QA\""
            }
        };
        CliError::usage(msg)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_result_exit_codes() {
        assert_eq!(
            wait_result_exit_code(&json!({"state": "completed"})),
            EXIT_OK
        );
        assert_eq!(
            wait_result_exit_code(&json!({"state": "stale"})),
            EXIT_STALE_PR
        );
        assert_eq!(
            wait_result_exit_code(&json!({"state": "failed", "error_code": "stale_pr"})),
            EXIT_STALE_PR
        );
        assert_eq!(
            wait_result_exit_code(&json!({"state": "cancelled"})),
            EXIT_USAGE_OR_ERROR
        );
    }
}
