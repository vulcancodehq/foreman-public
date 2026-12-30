use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use foreman_contract::schema::validate_command_result;
use foreman_protocol::{FOREMAN_DAEMON_UID_ENV, FOREMAN_LANE_CAP_ENV};
use foreman_test_support::ChildGuard;
use serde_json::Value;

const CLI_ENV_TO_SCRUB: &[&str] = &[
    FOREMAN_LANE_CAP_ENV,
    FOREMAN_DAEMON_UID_ENV,
    "FOREMAN_SOCKET",
    "FOREMAN_DAEMON_SOCKET",
    "FOREMAN_RELAY_SOCKET",
    "FOREMAN_DIAG_SOCKET",
    "FOREMAN_DIAG_UID",
    "FOREMAN_PRETTY_JSON",
    "PAIR_REVIEWER_SOCKET",
    "PAIR_REVIEWER_UID",
    "PAIR_QA_SOCKET",
    "PAIR_QA_LANE_SOCKET",
    "PAIR_QA_FOUNDER_SOCKET",
    "PAIR_QA_UID",
    "PAIR_RELAY_UID",
    "PAIR_LAUNCHER_FILE",
    "PAIR_TEST_SYSTEM_CONFIG",
    "PAIR_TEST_ROLES_FILE",
];

fn cli_cmd(binary: &str) -> Command {
    let mut cmd = Command::new(binary);
    for key in CLI_ENV_TO_SCRUB {
        cmd.env_remove(key);
    }
    cmd
}

pub(super) fn foreman_cmd() -> Command {
    cli_cmd(env!("CARGO_BIN_EXE_foreman-e2e-foreman"))
}

pub(super) fn pair_cmd() -> Command {
    cli_cmd(env!("CARGO_BIN_EXE_foreman-e2e-pair"))
}

pub(super) fn run_cli(sock: Option<&Path>, args: &[&str]) -> (i32, String, String) {
    run_foreman(sock, args, None)
}

pub(super) fn run_cli_with_stdin(
    sock: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> (i32, String, String) {
    run_foreman(Some(sock), args, stdin_bytes)
}

fn run_foreman(
    sock: Option<&Path>,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> (i32, String, String) {
    let mut cmd = foreman_cmd();
    if let Some(sock) = sock {
        cmd.arg("--socket").arg(sock);
    }
    cmd.args(args);
    let out = if let Some(bytes) = stdin_bytes {
        let mut child = ChildGuard::new(
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn foreman binary"),
        );
        let written = child
            .as_mut()
            .unwrap()
            .stdin
            .take()
            .unwrap()
            .write_all(bytes);
        if let Err(err) = written
            && err.kind() != ErrorKind::BrokenPipe
        {
            panic!("write foreman stdin: {err}");
        }
        child.wait_with_output()
    } else {
        cmd.output()
    }
    .expect("run foreman binary");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub(super) fn run_pair(args: &[&str], envs: &[(&str, &str)]) -> Output {
    pair_cmd()
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn pair binary")
}

pub(super) fn schema_result(command: &str, stdout: &str) -> Value {
    let result = serde_json::from_str(stdout).unwrap();
    validate_command_result(command, &result)
        .unwrap_or_else(|error| panic!("{command} emitted {result}: {error}"));
    result
}

pub(super) fn assert_schema_rejects(
    command: &str,
    valid: &Value,
    required: &[&str],
    malformed: &[(&str, Value)],
) {
    let removals = required.iter().map(|pointer| (*pointer, None));
    let replacements = malformed
        .iter()
        .map(|(pointer, value)| (*pointer, Some(value.clone())));
    for (pointer, replacement) in removals.chain(replacements) {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let mut invalid = valid.clone();
        let object = invalid
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .unwrap_or_else(|| panic!("{command} has no object at {parent:?}: {valid}"));
        let previous = match replacement {
            Some(value) => object.insert(key.to_owned(), value),
            None => object.remove(key),
        };
        assert!(previous.is_some(), "{command} omitted {pointer}: {valid}");
        assert!(
            validate_command_result(command, &invalid).is_err(),
            "{command} accepted invalid {pointer}: {invalid}"
        );
    }
}
