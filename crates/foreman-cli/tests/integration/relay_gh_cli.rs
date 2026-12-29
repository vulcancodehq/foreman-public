use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use foreman_ipc::peer::current_euid;
use foreman_protocol::{EXIT_USAGE_OR_ERROR, FOREMAN_LANE_CAP_ENV, RpcError};
use foreman_test_support::{ChildGuard, MockUnixRpcServer};
use serde_json::json;

#[test]
fn relay_gh_forwards_only_requested_stdin_and_propagates_binary_output() {
    let cap = "fixture-relay-gh-capability";
    let relay = MockUnixRpcServer::start("relay-gh.sock", move |op, params| {
        assert_eq!(op, "relay.gh");
        assert_eq!(params["capability"], cap);
        if params["argv"][2] == "13" {
            return Err(RpcError::new(
                format!("refused_{cap}"),
                format!("rejected {cap}"),
            ));
        }
        Ok(json!({
            "exit_code": 19,
            "stdout_b64": "AP9vdXQ=",
            "stderr_b64": "gGVycg==",
        }))
    });
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foreman"));
        command
            .env("FOREMAN_RELAY_SOCKET", &relay.socket_path)
            .env(FOREMAN_LANE_CAP_ENV, cap)
            .env_remove("PAIR_RELAY_UID")
            .args(["--timeout-ms", "5000", "relay-gh"]);
        command
    };

    let (reader, _writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let view = cli()
        .args(["pr", "view", "5", "--json", "title"])
        .stdin(Stdio::from(OwnedFd::from(reader)))
        .output()
        .unwrap();
    let mut edit = ChildGuard::new(
        cli()
            .args(["pr", "edit", "5", "--body-file=-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    edit.as_mut()
        .unwrap()
        .stdin
        .take()
        .unwrap()
        .write_all(b"\x00\x80\xff")
        .unwrap();

    for result in [view, edit.wait_with_output().unwrap()] {
        assert_eq!(result.status.code(), Some(19));
        assert_eq!(result.stdout, b"\x00\xffout");
        assert_eq!(result.stderr, b"\x80err");
    }
    let refusal = cli().args(["pr", "view", "13"]).output().unwrap();
    assert_eq!(refusal.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(refusal.stdout.is_empty());
    let error = String::from_utf8(refusal.stderr).unwrap();
    assert!(error.contains("[REDACTED]"));
    assert!(!error.contains(cap));

    for missing in [None, Some("  ")] {
        let mut cmd = cli();
        if let Some(value) = missing {
            cmd.env(FOREMAN_LANE_CAP_ENV, value);
        } else {
            cmd.env_remove(FOREMAN_LANE_CAP_ENV);
        }
        let result = cmd.args(["pr", "view", "5"]).output().unwrap();
        assert_eq!(result.status.code(), Some(EXIT_USAGE_OR_ERROR));
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains(FOREMAN_LANE_CAP_ENV));
    }
    let requests = relay.captured.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].1,
        json!({"capability": cap, "argv": ["pr", "view", "5", "--json", "title"]})
    );
    assert_eq!(
        requests[1].1,
        json!({
            "capability": cap, "argv": ["pr", "edit", "5", "--body-file=-"], "stdin_b64": "AID/",
        })
    );
}

#[test]
fn relay_gh_honours_the_relay_uid_override_and_refuses_before_rpc() {
    let cap = "fixture-relay-gh-uid-capability";
    let relay = MockUnixRpcServer::start("relay-gh-uid.sock", |_, _| {
        Ok(json!({ "exit_code": 0, "stdout_b64": "", "stderr_b64": "" }))
    });
    let run = |uid: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foreman"));
        command
            .env("FOREMAN_RELAY_SOCKET", &relay.socket_path)
            .env(FOREMAN_LANE_CAP_ENV, cap)
            .env_remove("PAIR_RELAY_UID")
            .args(["--timeout-ms", "5000", "relay-gh", "pr", "view", "5"]);
        if let Some(uid) = uid {
            command.env("PAIR_RELAY_UID", uid);
        }
        let output = command.output().unwrap();
        let requests = std::mem::take(&mut *relay.captured.lock().unwrap()).len();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains(cap));
        ((output.status.code(), requests), stderr)
    };

    let accepted = (Some(0), 1);
    let refused = (Some(EXIT_USAGE_OR_ERROR), 0);
    let matching = current_euid().to_string();
    let other = current_euid().wrapping_add(1).to_string();
    for (uid, expected) in [
        (None, accepted),
        (Some(matching.as_str()), accepted),
        (Some(other.as_str()), refused),
    ] {
        assert_eq!(run(uid).0, expected, "{uid:?}");
    }

    let (outcome, stderr) = run(Some("relay-user"));
    assert_eq!(outcome, refused);
    assert!(stderr.contains("PAIR_RELAY_UID"));
}
