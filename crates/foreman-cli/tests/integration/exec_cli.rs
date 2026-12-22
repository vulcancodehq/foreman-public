//! Out-of-process integration tests for `foreman exec` signal forwarding, grandchild PGID
//! termination, heartbeat revocation, bounded `--json` capture, inherited-pipe lease release,
//! and the zero-Tokio production dependency invariant.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use foreman_protocol::{
    ERR_FORBIDDEN, EXIT_OK, EXIT_USAGE_OR_ERROR, FOREMAN_DAEMON_UID_ENV, FOREMAN_LANE_CAP_ENV,
    RpcError,
};
use foreman_test_support::{ChildGuard, MockUnixRpcServer, wait_for_condition};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use serde_json::{Value, json};
use tempfile::TempDir;

fn foreman_exec_cmd(sock: &Path, json_mode: bool, script: &str) -> Command {
    let mut cmd = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_foreman")));
    cmd.env_remove(FOREMAN_LANE_CAP_ENV)
        .env_remove(FOREMAN_DAEMON_UID_ENV);
    if json_mode {
        cmd.arg("--json");
    }
    cmd.arg("--socket").arg(sock);
    cmd.args(["exec", "--slot", "build", "--", "/bin/sh", "-c", script]);
    cmd
}

fn start_slot_server(
    name: &str,
    expires_at: &'static str,
    on_release: impl Fn() + Send + Sync + 'static,
    on_heartbeat: impl Fn() -> Result<(), RpcError> + Send + Sync + 'static,
) -> MockUnixRpcServer {
    MockUnixRpcServer::start(name, move |op, _| {
        let lease = || {
            json!({
                "lease_id": "exec-test-lease", "kind": "build", "slot_index": 0,
                "holder_id": "founder", "acquired_at": "2026-12-12T00:00:00Z",
                "heartbeat_at": "2026-12-12T00:00:00Z", "expires_at": expires_at,
            })
        };
        match op {
            "slot.acquire" => Ok(lease()),
            "slot.release" => {
                on_release();
                Ok(lease())
            }
            "slot.heartbeat" => on_heartbeat().map(|()| lease()),
            other => Err(RpcError::new("unknown_op", other)),
        }
    })
}

struct PidKillGuard(Pid);
impl Drop for PidKillGuard {
    fn drop(&mut self) {
        let _ = kill(self.0, Signal::SIGKILL);
    }
}

fn read_pid_line(child: &mut Child, prefix: &str) -> Pid {
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let raw: i32 = line
        .trim()
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("expected {prefix}<pid>, got {line:?}"))
        .parse()
        .unwrap();
    Pid::from_raw(raw)
}

fn assert_pid_dead(pid: Pid) {
    wait_for_condition(Duration::from_secs(2), || {
        matches!(kill(pid, None), Err(Errno::ESRCH)).then_some(())
    })
    .unwrap_or_else(|_| panic!("process {pid} remained alive"));
}

#[test]
fn exec_sigterm_terminates_leader_and_sigterm_trapping_grandchild_and_releases_slot() {
    let releases = Arc::new(AtomicUsize::new(0));
    let rel_srv = Arc::clone(&releases);
    let server = start_slot_server(
        "exec-sigterm.sock",
        "2026-12-12T00:02:00Z",
        move || {
            rel_srv.fetch_add(1, Ordering::SeqCst);
        },
        || Ok(()),
    );

    let script =
        r#"/bin/sh -c 'trap "" TERM; printf "READY %d\n" "$$"; exec sleep 60' & exec sleep 60"#;
    let mut child = ChildGuard::new(
        foreman_exec_cmd(&server.socket_path, false, script)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let gc_pid = read_pid_line(child.as_mut().unwrap(), "READY ");
    let _gc_guard = PidKillGuard(gc_pid);
    kill(
        Pid::from_raw(i32::try_from(child.as_mut().unwrap().id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();

    assert_eq!(child.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    assert_pid_dead(gc_pid);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

#[test]
fn exec_heartbeat_revocation_terminates_child_group_and_scrubs_capability() {
    let secret = "v1.exec_revocation_secret_token.deadbeef";
    let tmp = TempDir::new().unwrap();
    let ready_path = tmp.path().join("ready");
    let hold_path = tmp.path().join("hold");
    for path in [&ready_path, &hold_path] {
        mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    }
    let ready = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ready_path)
        .unwrap();
    let ready = Mutex::new(BufReader::new(ready));
    let (hb_tx, hb_rx) = mpsc::sync_channel::<Pid>(1);
    let secret_srv = secret.to_owned();
    let server = start_slot_server(
        "exec-revoke.sock",
        "2026-12-12T00:00:03Z",
        || {},
        move || {
            let mut reader = ready.lock().unwrap();
            let mut fds = [PollFd::new(reader.get_ref().as_fd(), PollFlags::POLLIN)];
            assert_eq!(poll(&mut fds, 5_000_u16).unwrap(), 1);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            hb_tx
                .send(Pid::from_raw(line.trim().parse().unwrap()))
                .unwrap();
            Err(RpcError::new(
                ERR_FORBIDDEN,
                format!("lane capability {secret_srv} revoked"),
            ))
        },
    );

    let euid = foreman_ipc::current_euid().to_string();
    let script = r#"printf '%d\n' "$$" > "$1"; read -r blocked < "$2""#;
    let mut child = ChildGuard::new(
        foreman_exec_cmd(&server.socket_path, true, script)
            .arg("_")
            .arg(&ready_path)
            .arg(&hold_path)
            .env(FOREMAN_LANE_CAP_ENV, secret)
            .env(FOREMAN_DAEMON_UID_ENV, &euid)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let target_pid = hb_rx
        .recv_timeout(Duration::from_secs(8))
        .expect("heartbeat should check the running child");
    let _target_guard = PidKillGuard(target_pid);

    let mut stdout_pipe = child.as_mut().unwrap().stdout.take().unwrap();
    let mut stderr_pipe = child.as_mut().unwrap().stderr.take().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(EXIT_USAGE_OR_ERROR));
    assert_pid_dead(target_pid);

    let (mut stdout, mut stderr) = (String::new(), String::new());
    stdout_pipe.read_to_string(&mut stdout).unwrap();
    stderr_pipe.read_to_string(&mut stderr).unwrap();
    let err_json: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON error envelope ({e}): stdout={stdout:?}"));
    assert_eq!(err_json["exit"], EXIT_USAGE_OR_ERROR);
    let err_msg = err_json["error"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("slot lease revoked") && err_msg.contains("[REDACTED]"),
        "err_json={err_json}"
    );
    assert!(!err_msg.contains(secret), "secret leaked in {err_json}");
    assert!(
        stderr.contains("slot lease revoked") && stderr.contains("[REDACTED]"),
        "stderr={stderr}"
    );
    assert!(!stderr.contains(secret), "secret leaked in stderr={stderr}");
}

#[test]
fn exec_json_caps_large_stdout_and_reports_truncation_flags() {
    let releases = Arc::new(AtomicUsize::new(0));
    let rel_srv = Arc::clone(&releases);
    let server = start_slot_server(
        "exec-cap.sock",
        "2026-12-12T00:02:00Z",
        move || {
            rel_srv.fetch_add(1, Ordering::SeqCst);
        },
        || Ok(()),
    );

    let script = r#"dd if=/dev/zero bs=4096 count=260 2>/dev/null | tr '\0' 'a'; printf 'TAIL_OK'; printf 'err-ok' >&2"#;
    let out = foreman_exec_cmd(&server.socket_path, true, script)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            &parsed["exit_code"],
            &parsed["stdout_truncated"],
            &parsed["stderr_truncated"]
        ),
        (&json!(0), &json!(true), &json!(false))
    );
    assert_eq!(parsed["stderr"], "err-ok");
    let stdout = parsed["stdout"].as_str().unwrap();
    assert_eq!(stdout.len(), 1024 * 1024);
    assert!(stdout.ends_with("TAIL_OK"));
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

#[test]
fn exec_json_releases_slot_and_restores_signals_before_inherited_pipe_eof() {
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let server = start_slot_server(
        "exec-pipe.sock",
        "2026-12-12T00:02:00Z",
        move || {
            let _ = release_tx.try_send(());
        },
        || Ok(()),
    );

    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("holder.pid");
    let mut child = ChildGuard::new(
        foreman_exec_cmd(
            &server.socket_path,
            true,
            r#"sleep 60 & printf '%d\n' "$!" > "$1"; exit 0"#,
        )
        .arg("_")
        .arg(&pid_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap(),
    );

    release_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("slot.release must not wait for inherited pipe EOF");
    let holder_raw: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _holder_guard = PidKillGuard(Pid::from_raw(holder_raw));

    kill(
        Pid::from_raw(i32::try_from(child.as_mut().unwrap().id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.signal() == Some(libc::SIGTERM) || status.code() == Some(128 + libc::SIGTERM),
        "expected SIGTERM termination, got {status:?}"
    );
}

#[test]
fn foreman_cli_normal_dependencies_exclude_tokio() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let out = Command::new(cargo)
        .args([
            "tree",
            "--locked",
            "--offline",
            "--manifest-path",
            manifest.to_str().unwrap(),
            "-p",
            "foreman-cli",
            "-e",
            "normal",
            "--prefix",
            "none",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(
        tree.lines().any(|l| l.starts_with("foreman-cli ")),
        "expected foreman-cli root in cargo tree output:\n{tree}"
    );
    let bad: Vec<_> = tree
        .lines()
        .filter(|l| l.starts_with("tokio ") || l.starts_with("tokio-"))
        .collect();
    assert!(
        bad.is_empty(),
        "found tokio in foreman-cli normal deps: {bad:?}"
    );
}
