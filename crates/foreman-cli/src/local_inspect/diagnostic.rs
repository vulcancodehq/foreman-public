use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use foreman_ipc::cli::{CliError, emit_result, validate_socket_override, write_stdout_line};
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient, non_empty_os_path};
use foreman_protocol::{
    DIAG_SOCKET, EXIT_FINDINGS, EXIT_OK, MAX_ARTIFACT_FRAME_BYTES, RepoSlug, SocketEndpoint,
    StatusParams, validate_commit_sha,
};
use serde_json::{Value, json};

use crate::RpcOptions;

const DEFAULT_DIAG_READ_TIMEOUT_SECS: u64 = 125;
const MAX_DIAG_JOB_TIMEOUT_SECS: u64 = 1800;
const FOREMAN_DIAG_SOCKET_ENV: &str = "FOREMAN_DIAG_SOCKET";
const FOREMAN_DIAG_UID_ENV: &str = "FOREMAN_DIAG_UID";

#[derive(Debug, Args)]
pub(crate) struct RunDiagnosticArgs {
    /// Repository slug (`owner/name`).
    #[arg(value_name = "REPO")]
    repo: String,
    /// 40-char commit SHA to diagnose (resolved from `foremand status` default_sha if omitted).
    #[arg(long = "ref", value_name = "SHA")]
    commit_ref: Option<String>,
    /// Diagnostic command string to run (whitespace-separated argv; or pass `-- <argv>...`).
    #[arg(long, value_name = "CMD")]
    command: Option<String>,
    /// Override `foreman-diagd` Unix socket path (or set FOREMAN_DIAG_SOCKET).
    #[arg(long, value_name = "PATH")]
    diag_socket: Option<PathBuf>,
    /// Trailing argv passed directly to `diag.pr_check` when `--command` is omitted.
    #[arg(last = true, allow_hyphen_values = true, value_name = "ARGV")]
    trailing: Vec<String>,
}

pub(crate) fn run_diagnostic(
    rpc: RpcOptions<'_>,
    args: RunDiagnosticArgs,
) -> Result<i32, CliError> {
    let slug = RepoSlug::parse(&args.repo)
        .map_err(|e| CliError::usage(format!("invalid repository: {e}")))?;
    validate_socket_override("--diag-socket", args.diag_socket.as_deref())?;

    let argv = diagnostic_argv(args.command, args.trailing)?;
    let commit_sha = diagnostic_commit(rpc, &slug, args.commit_ref)?;
    let res = call_diagnostic(rpc, args.diag_socket.as_deref(), &slug, &commit_sha, &argv)?;

    let exit_code = res.get("exit_code").and_then(Value::as_i64).unwrap_or(1);
    let timed_out = res
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let job_id = res.get("job_id").and_then(Value::as_str).unwrap_or("?");
    let summary = res
        .get("stdout_summary")
        .and_then(Value::as_str)
        .unwrap_or("");

    emit_result(rpc.json, &res, || {
        write_stdout_line(&format!(
            "foreman run-diagnostic {} ({}): job={job_id} exit={exit_code} timed_out={timed_out}",
            slug.canonical().as_str(),
            commit_sha.get(..7).unwrap_or(&commit_sha)
        ))?;
        if !summary.is_empty() {
            write_stdout_line(summary)?;
        }
        Ok(())
    })?;

    Ok(if exit_code == 0 && !timed_out {
        EXIT_OK
    } else {
        EXIT_FINDINGS
    })
}

fn diagnostic_argv(
    command: Option<String>,
    trailing: Vec<String>,
) -> Result<Vec<String>, CliError> {
    let argv: Vec<String> = match (command, trailing.is_empty()) {
        (Some(cmd), true) => cmd.split_whitespace().map(ToOwned::to_owned).collect(),
        (None, false) => trailing,
        (Some(_), false) => {
            return Err(CliError::usage(
                "provide either --command <CMD> or trailing -- <ARGV>..., not both",
            ));
        }
        (None, true) => {
            return Err(CliError::usage(
                "provide --command <CMD> or trailing -- <ARGV>...",
            ));
        }
    };
    if argv.is_empty() || argv.iter().any(|a| a.is_empty() || a.contains('\0')) {
        return Err(CliError::usage(
            "diagnostic command argv must be non-empty and free of NUL bytes",
        ));
    }

    Ok(argv)
}

fn diagnostic_commit(
    rpc: RpcOptions<'_>,
    slug: &RepoSlug,
    raw: Option<String>,
) -> Result<String, CliError> {
    match raw {
        Some(raw) => validate_commit_sha(&raw).ok_or_else(|| {
            CliError::usage(format!(
                "--ref must be a valid 40-char hex SHA, got {raw:?}"
            ))
        }),
        None => {
            let status = rpc.call_unary(
                "status",
                &StatusParams {
                    repo: Some(slug.canonical().as_str().to_owned()),
                },
            )?;
            status
                .pointer("/repos/0/default_sha")
                .and_then(Value::as_str)
                .and_then(validate_commit_sha)
                .ok_or_else(|| {
                    CliError::usage(
                        "repository has no default_sha in foremand; pass --ref <40-hex-sha>",
                    )
                })
        }
    }
}

fn call_diagnostic(
    rpc: RpcOptions<'_>,
    socket: Option<&Path>,
    slug: &RepoSlug,
    commit_sha: &str,
    argv: &[String],
) -> Result<Value, CliError> {
    let diag_sock = socket
        .and_then(|p| non_empty_os_path(Some(p.as_os_str())))
        .or_else(|| non_empty_os_path(std::env::var_os(FOREMAN_DIAG_SOCKET_ENV).as_deref()))
        .unwrap_or_else(|| PathBuf::from(DIAG_SOCKET));
    let env_uid = foreman_ipc::peer::parse_expected_uid_value(
        std::env::var_os(FOREMAN_DIAG_UID_ENV).as_deref(),
        FOREMAN_DIAG_UID_ENV,
    )
    .map_err(|e| CliError::usage(e.to_string()))?;
    let expected_uid = foreman_ipc::peer::resolve_sidecar_expected_peer_uid(
        &diag_sock,
        SocketEndpoint::Diag,
        env_uid,
    )
    .map_err(|e| CliError::runtime(format!("{e}; set {FOREMAN_DIAG_UID_ENV}")))?;
    let write_timeout = rpc
        .explicit_timeout
        .unwrap_or(crate::rpc_client::DEFAULT_RPC_TIMEOUT);
    let forwarded_timeout_secs = rpc
        .explicit_timeout
        .map(|d| d.as_secs().clamp(1, MAX_DIAG_JOB_TIMEOUT_SECS));
    let read_timeout = match forwarded_timeout_secs {
        Some(secs) => Duration::from_secs(secs.saturating_add(5)),
        None => Duration::from_secs(DEFAULT_DIAG_READ_TIMEOUT_SECS),
    };

    let mut client = SyncUnixRpcClient::connect(
        &diag_sock,
        SyncRpcConfig {
            read_timeout: Some(read_timeout),
            write_timeout: Some(write_timeout),
            max_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
            expected_peer_uid: Some(expected_uid),
        },
    )
    .map_err(|e| CliError::runtime(format!("diagd connection failed: {e}")))?;

    let mut payload = json!({
        "repo": slug.canonical().as_str(),
        "commit_sha": commit_sha,
        "command": argv,
    });
    if let Some(secs) = forwarded_timeout_secs {
        payload["timeout_secs"] = json!(secs);
    }
    client
        .call("diag.pr_check", payload)
        .map_err(|e| CliError::runtime(format!("diag.pr_check failed: {e}")))
}
