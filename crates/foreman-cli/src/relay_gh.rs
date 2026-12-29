use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STD};
use clap::Args;
use foreman_ipc::cli::CliError;
use foreman_ipc::peer::{parse_expected_uid_value, resolve_sidecar_expected_peer_uid};
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient, non_empty_os_path};
use foreman_protocol::relay::{
    GH_EXEC_TIMEOUT_SECS, MAX_GH_STDIN_BYTES, RelayGhResult, gh_value_flag, split_gh_flag,
};
use foreman_protocol::{FOREMAN_LANE_CAP_ENV, RELAY_SOCKET, SocketEndpoint};
use serde_json::json;

use crate::RpcOptions;

const PAIR_RELAY_UID_ENV: &str = "PAIR_RELAY_UID";

#[derive(Debug, Args)]
pub(crate) struct RelayGhArgs {
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        value_name = "GH_ARG"
    )]
    args: Vec<String>,
}

pub(crate) fn run(rpc: RpcOptions<'_>, args: RelayGhArgs) -> Result<i32, CliError> {
    let capability = std::env::var(FOREMAN_LANE_CAP_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            CliError::usage(format!("{FOREMAN_LANE_CAP_ENV} must be set for relay-gh"))
        })?;
    let cap = capability.trim();
    let error = |message: String| CliError::runtime(message.replace(cap, "[REDACTED]"));

    let socket = non_empty_os_path(std::env::var_os("FOREMAN_RELAY_SOCKET").as_deref())
        .unwrap_or_else(|| PathBuf::from(RELAY_SOCKET));
    let env_uid = parse_expected_uid_value(
        std::env::var_os(PAIR_RELAY_UID_ENV).as_deref(),
        PAIR_RELAY_UID_ENV,
    )
    .map_err(|err| CliError::usage(err.to_string()))?;
    let expected_peer_uid =
        resolve_sidecar_expected_peer_uid(&socket, SocketEndpoint::Relay, env_uid)
            .map_err(|err| error(format!("relay-gh peer UID: {err}")))?;
    let mut params = json!({ "capability": cap, "argv": args.args });
    if reads_stdin(&args.args) && !io::stdin().is_terminal() {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take((MAX_GH_STDIN_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|err| CliError::runtime(format!("read relay-gh stdin: {err}")))?;
        if bytes.len() > MAX_GH_STDIN_BYTES {
            return Err(CliError::usage("relay-gh stdin exceeds 1 MiB"));
        }
        params["stdin_b64"] = json!(BASE64_STD.encode(bytes));
    }

    let result: RelayGhResult = serde_json::from_value(
        SyncUnixRpcClient::connect(
            &socket,
            SyncRpcConfig {
                read_timeout: Some(
                    rpc.explicit_timeout
                        .unwrap_or(Duration::from_secs(GH_EXEC_TIMEOUT_SECS + 15)),
                ),
                write_timeout: Some(rpc.default_timeout()),
                expected_peer_uid: Some(expected_peer_uid),
                ..SyncRpcConfig::default()
            },
        )
        .and_then(|mut client| client.call("relay.gh", params))
        .map_err(|err| error(format!("relay-gh: {err}")))?,
    )
    .map_err(|_| CliError::runtime("invalid relay.gh response"))?;
    let stdout = decode_output(&result.stdout_b64)?;
    let stderr = decode_output(&result.stderr_b64)?;
    let mut out = io::stdout().lock();
    out.write_all(&stdout)
        .and_then(|()| out.flush())
        .map_err(|err| CliError::runtime(format!("write relay-gh stdout: {err}")))?;
    io::stderr()
        .lock()
        .write_all(&stderr)
        .map_err(|err| CliError::runtime(format!("write relay-gh stderr: {err}")))?;
    Ok(result.exit_code)
}

fn decode_output(encoded: &str) -> Result<Vec<u8>, CliError> {
    BASE64_STD
        .decode(encoded)
        .map_err(|_| CliError::runtime("invalid base64 in relay.gh response"))
}

fn reads_stdin(argv: &[String]) -> bool {
    let command = (
        argv.first().map(String::as_str),
        argv.get(1).map(String::as_str),
    );
    let api = command.0 == Some("api");
    let pr_body = matches!(command, (Some("pr"), Some("create" | "edit" | "merge")));
    let mut args = argv
        .iter()
        .skip(if api { 1 } else { 2 })
        .map(String::as_str);
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            continue;
        }
        let (flag, attached) = split_gh_flag(arg);
        if !gh_value_flag(flag) {
            continue;
        }
        let Some(value) = attached.or_else(|| args.next()) else {
            break;
        };
        let consumes_stdin = match flag {
            "--input" if api => value == "-",
            "--body-file" | "-F" if pr_body => value == "-",
            "--field" | "-F" if api => value
                .split_once('=')
                .is_some_and(|(_, field)| field == "@-"),
            _ => false,
        };
        if consumes_stdin {
            return true;
        }
    }
    false
}
