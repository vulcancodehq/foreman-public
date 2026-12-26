use std::path::{Path, PathBuf};

use clap::Args;
use foreman_protocol::MAX_ARTIFACT_FRAME_BYTES;
use serde_json::{Map, Value, json};

use crate::local::launcher_limits;
use crate::rpc_client::{SocketKind, lane_capability};
use crate::{
    CliError, GlobalRpcConfig, JsonView, emit_json_or, read_bounded_utf8, validate_repo_pr,
    validate_sha40,
};

/// Maximum JSON input payload read locally for small QA control operations (`qa.gate`, 1 MiB).
pub const MAX_QA_CONTROL_INPUT_BYTES: usize = 1024 * 1024;

/// Maximum JSON input payload read locally for artifact-bearing QA operations (`qa.assess`, `qa.publish`, 64 MiB).
pub const MAX_QA_ARTIFACT_INPUT_BYTES: usize = MAX_ARTIFACT_FRAME_BYTES;

#[derive(Debug, Args)]
pub struct StatusQaArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "PR")]
    pub pr: u64,
    #[arg(long, value_name = "SHA40")]
    pub head: String,
    #[arg(long, value_name = "SHA40")]
    pub base: String,
    /// Route to `qa-founder.sock` instead of `qa-lane.sock`.
    #[arg(long)]
    pub founder: bool,
}

#[derive(Debug, Args)]
pub struct QaPingArgs {
    /// Route to `qa-founder.sock` instead of `qa-lane.sock`.
    #[arg(long)]
    pub founder: bool,
}

#[derive(Debug, Args)]
pub struct QaPayloadArgs {
    /// Path to a JSON object payload, or `-` to read from stdin.
    #[arg(long, value_name = "JSON_PATH|-")]
    pub input: PathBuf,
    /// Route to `qa-founder.sock` instead of `qa-lane.sock`.
    #[arg(long)]
    pub founder: bool,
}

#[derive(Debug, Args)]
pub struct QaAssessArgs {
    /// Path to a JSON object payload, or `-` to read from stdin (capped at 64 MiB).
    #[arg(long, value_name = "JSON_PATH|-")]
    pub input: PathBuf,
}

fn read_qa_json_object(path: &Path, max_bytes: usize) -> Result<Map<String, Value>, CliError> {
    let text = read_bounded_utf8(path, max_bytes, "--input")?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| CliError::usage(format!("--input is not valid JSON: {e}")))?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(CliError::usage(
            "--input JSON payload must be a JSON object",
        )),
    }
}

const fn socket_kind(founder: bool) -> SocketKind {
    if founder {
        SocketKind::QaFounder
    } else {
        SocketKind::QaLane
    }
}

fn call_operation(
    cfg: &GlobalRpcConfig<'_>,
    founder: bool,
    op: &str,
    mut params: Map<String, Value>,
) -> Result<Value, CliError> {
    let kind = socket_kind(founder);
    if founder {
        params.remove("capability");
        return cfg.call(kind, op, Value::Object(params));
    }
    cfg.call_with_capability(kind, op, params, lane_capability())
}

/// Reports that the supervisor runs without Visual QA, instead of calling a socket that is absent
/// on purpose. Returns `None` when Visual QA is on.
fn report_disabled(
    cfg: &GlobalRpcConfig<'_>,
    op: &str,
    mut report: Value,
) -> Result<Option<i32>, CliError> {
    if !launcher_limits()?.visual_qa_disabled {
        return Ok(None);
    }
    for field in ["status", "state"] {
        report[field] = json!("disabled");
    }
    report["advisory"] = json!(true);
    report["outstanding"] = json!([]);
    report["unavailable_reason"] = json!("visual_qa_disabled");
    emit_json_or(cfg.json, &report, || {
        format!("{op}: disabled (this Foreman host runs without Visual QA)")
    })
    .map(Some)
}

pub fn run_status_qa(cfg: &GlobalRpcConfig<'_>, args: &StatusQaArgs) -> Result<i32, CliError> {
    validate_repo_pr(&args.repo, args.pr)?;
    let head = validate_sha40("--head", &args.head)?;
    let base = validate_sha40("--base", &args.base)?;
    let params = Map::from_iter([
        ("repo".into(), json!(args.repo)),
        ("pr".into(), json!(args.pr)),
        ("head_sha".into(), json!(head)),
        ("base_sha".into(), json!(base)),
    ]);
    if let Some(exit) = report_disabled(cfg, "qa.status", Value::Object(params.clone()))? {
        return Ok(exit);
    }
    let res = call_operation(cfg, args.founder, "qa.status", params)?;
    emit_json_or(cfg.json, &res, || {
        let st = if res["unavailable_reason"] == "qa_app_unconfigured" {
            "unconfigured (Visual QA App unavailable for this repository)"
        } else {
            res.get("state")
                .or_else(|| res.pointer("/qa/state"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        };
        format!("qa status {}#{}@{head} state={st}", args.repo, args.pr)
    })
}

pub fn run_qa_ping(cfg: &GlobalRpcConfig<'_>, args: &QaPingArgs) -> Result<i32, CliError> {
    let kind = socket_kind(args.founder);
    if let Some(exit) = report_disabled(cfg, "qa.ping", json!({}))? {
        return Ok(exit);
    }
    let res = cfg.call(kind, "qa.ping", json!({}))?;
    emit_json_or(cfg.json, &res, || {
        let v = JsonView(&res);
        format!(
            "qa {} (channel={})",
            v.str("status", "ok"),
            v.str("channel", kind.label())
        )
    })
}

pub fn run_qa_publish(cfg: &GlobalRpcConfig<'_>, args: &QaPayloadArgs) -> Result<i32, CliError> {
    let params = read_qa_json_object(&args.input, MAX_QA_ARTIFACT_INPUT_BYTES)?;
    if let Some(exit) = report_disabled(cfg, "qa.publish", json!({}))? {
        return Ok(exit);
    }
    let res = call_operation(cfg, args.founder, "qa.publish", params)?;
    emit_qa_result("qa.publish", &res, cfg.json)
}

pub fn run_qa_gate(cfg: &GlobalRpcConfig<'_>, args: &QaPayloadArgs) -> Result<i32, CliError> {
    let params = read_qa_json_object(&args.input, MAX_QA_CONTROL_INPUT_BYTES)?;
    if let Some(exit) = report_disabled(cfg, "qa.gate", json!({}))? {
        return Ok(exit);
    }
    let res = call_operation(cfg, args.founder, "qa.gate", params)?;
    emit_qa_result("qa.gate", &res, cfg.json)
}

pub fn run_qa_assess(cfg: &GlobalRpcConfig<'_>, args: &QaAssessArgs) -> Result<i32, CliError> {
    if cfg.qa_socket.is_some() {
        return Err(CliError::usage(
            "--qa-socket cannot override qa-assess; use PAIR_QA_FOUNDER_SOCKET",
        ));
    }
    let params = read_qa_json_object(&args.input, MAX_QA_ARTIFACT_INPUT_BYTES)?;
    if let Some(exit) = report_disabled(cfg, "qa.assess", json!({}))? {
        return Ok(exit);
    }
    let res = call_operation(cfg, true, "qa.assess", params)?;
    emit_qa_result("qa.assess", &res, cfg.json)
}

fn emit_qa_result(op: &str, res: &Value, json_mode: bool) -> Result<i32, CliError> {
    emit_json_or(json_mode, res, || {
        let st = res
            .get("status")
            .or_else(|| res.get("verdict"))
            .and_then(Value::as_str)
            .unwrap_or("ok");
        format!("{op}: {st}")
    })
}
