#![cfg(feature = "async-runtime")]
//! End-to-end deterministic integration tests for `LaneRuntime`, kernel process
//! supervision (`kqueue` on macOS, `Child` + `pidfd_open` on Linux), streaming pipe
//! capture, environment isolation, process-group signaling, and PID-reuse protection.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child as StdChild, Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;

use foreman_protocol::{FOREMAN_LANE_CAP_ENV, LaneAccount, LaneExitOutcome};
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome,
};
use foreman_runtime::{
    FOREMAN_PORT_BASE_ENV, FOREMAN_PORT_COUNT_ENV, LaneRuntime, LocalPosixRuntime, OutputLimits,
    OutputStream, PortPoolConfig, PrivilegeStrategy, ProcessIdentity, RuntimeError,
    SignalAuthority, SpawnSpec, StopAction, SudoSignalAuthority, list_live_pgid_members,
    process_start_time_ns, signal_process_group, verify_process_identity, verify_process_in_pgid,
};
use uuid::Uuid;

struct ProcessCleanupGuard(Option<ProcessIdentity>);

impl ProcessCleanupGuard {
    fn new(identity: ProcessIdentity) -> Self {
        Self(Some(identity))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessCleanupGuard {
    fn drop(&mut self) {
        if let Some(identity) = self.0.take() {
            let _ = signal_process_group(identity, libc::SIGKILL);
        }
    }
}

struct StdChildGuard(Option<StdChild>);

impl StdChildGuard {
    fn new(child: StdChild) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child present").id()
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.as_mut().and_then(|c| c.stdout.take())
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_reap(&mut self) -> std::process::ExitStatus {
        self.0.take().expect("child present").wait().unwrap()
    }
}

impl Drop for StdChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn sh_spec(workspace: &std::path::Path, script: &str) -> SpawnSpec {
    SpawnSpec {
        attempt_id: Uuid::new_v4(),
        repo: "vulcancodehq/foreman".to_owned(),
        issue: 101,
        account: LaneAccount::Primary,
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".to_owned(), script.to_owned()],
        workspace_path: workspace.to_path_buf(),
        capability_token: None,
        env_allowlist: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        privilege: PrivilegeStrategy::CurrentUser,
        output_limits: OutputLimits::default(),
        sandbox: None,
        stdin_bytes: None,
    }
}

async fn wait_for_stdout_marker(
    output_rx: &mut tokio::sync::mpsc::Receiver<foreman_runtime::OutputChunk>,
    marker: &str,
) -> String {
    let mut accumulated = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = output_rx.recv().await {
            if chunk.stream == OutputStream::Stdout {
                accumulated.push_str(&String::from_utf8_lossy(&chunk.bytes));
                if accumulated.contains(marker) {
                    return;
                }
            }
        }
        panic!("stdout closed before marker {marker:?}; got {accumulated:?}");
    })
    .await
    .expect("timed out waiting for child readiness marker");
    accumulated
}

fn wait_for_std_marker(mut stdout: std::process::ChildStdout, marker: &str) {
    let mut buf = [0u8; 64];
    let mut acc = String::new();
    while !acc.contains(marker) {
        let n = stdout.read(&mut buf).unwrap();
        assert!(n > 0, "external child stdout closed before {marker:?}");
        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
}

#[tokio::test]
async fn lane_runtime_is_object_safe_and_reports_exit_outcomes() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime: Arc<dyn LaneRuntime> = Arc::new(LocalPosixRuntime::with_defaults().unwrap());

    let cases = [0, 7, 42].map(|code| (format!("exit {code}"), LaneExitOutcome::Exited { code }));
    let cases = cases.into_iter();
    #[cfg(target_os = "linux")]
    let cases = {
        let signal = libc::SIGRTMIN();
        cases.chain([(
            format!("kill -{signal} \"$$\""),
            LaneExitOutcome::Signaled { signal },
        )])
    };
    for (script, expected) in cases {
        let spec = sh_spec(tmp.path(), &script);
        let spawned = runtime.spawn(spec).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), spawned.exit_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, expected);
    }
}

#[tokio::test]
async fn direct_pipe_session_keeps_its_leader_reserved_during_group_cleanup() {
    use foreman_protocol::models::HarnessKind;
    use foreman_runtime::{
        DirectPipeTransport, SessionDescriptor, SessionExecutor, SessionProcess, SessionRequest,
        SessionRole,
    };

    let tmp = tempfile::tempdir().unwrap();
    let ready = tmp.path().join("ready");
    nix::unistd::mkfifo(&ready, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let mut command = tokio::process::Command::new("/bin/sh");
    command.args([
        "-c",
        r#"
leader=$$
(
    trap 'if kill -0 "$leader" 2>/dev/null; then printf "leader reserved\n"; fi; printf "diagnostic\n" >&2; exit 0' TERM
    printf 'ready\n' > "$1"
    while :; do :; done
) &
IFS= read -r ready < "$1"
exit 27
"#,
        "runtime-test",
    ]);
    command.arg(ready);
    let executor: &dyn SessionExecutor = &DirectPipeTransport;
    let descriptor = SessionDescriptor {
        role: SessionRole::Reviewer,
        repo: "example/project".to_owned(),
        target_id: "42".to_owned(),
        harness: Some(HarnessKind::Codex),
        model: Some("review-model".to_owned()),
        session_id: "test-session".to_owned(),
        attachable: true,
    };
    let (handle, process) = executor
        .start(
            descriptor,
            SessionRequest::Subprocess {
                command,
                options: IsolatedSubprocessOptions {
                    stdin_bytes: None,
                    max_stdout_bytes: 128,
                    max_stderr_bytes: 4,
                    timeout: Duration::from_secs(5),
                    cancel_grace: Duration::from_millis(500),
                    drain_policy: OutputDrainPolicy::UntilDeadline,
                },
                cancel: None,
                on_spawn: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(handle.session_id, "test-session");
    assert_eq!(handle.role, SessionRole::Reviewer);
    let telemetry = serde_json::to_value(handle.descriptor).unwrap();
    assert_eq!(telemetry["role"], "reviewer");
    assert_eq!(telemetry["attachable"], false);
    let SessionProcess::Subprocess(outcome) = process else {
        panic!("expected a subprocess outcome");
    };
    let SubprocessOutcome::Exited {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    } = outcome.await.unwrap()
    else {
        panic!("expected the subprocess to exit normally");
    };
    assert_eq!(status.code(), Some(27));
    assert_eq!(stdout, b"leader reserved\n", "stderr: {stderr:?}");
    assert!(!stdout_truncated);
    assert_eq!(stderr, b"diag");
    assert!(stderr_truncated);
}

#[tokio::test]
async fn spawn_enforces_clean_env_and_injects_ports_and_capability() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::new(PortPoolConfig {
        base_port: 56_000,
        stride: 25,
        max_slots: 4,
    })
    .unwrap();

    // Pick an existing parent env variable not in our allowlist to prove clean env isolation.
    let leaked_key = std::env::vars()
        .find(|(k, _)| {
            !matches!(
                k.as_str(),
                "PATH"
                    | "PWD"
                    | "SHLVL"
                    | "_"
                    | "ALLOWED_VAR"
                    | FOREMAN_PORT_BASE_ENV
                    | FOREMAN_PORT_COUNT_ENV
                    | FOREMAN_LANE_CAP_ENV
            )
        })
        .map(|(k, _)| k);

    let mut spec = sh_spec(tmp.path(), "env");
    spec.capability_token = Some("v1.payload.sig".to_owned());
    spec.env_allowlist
        .insert("ALLOWED_VAR".to_owned(), "present".to_owned());

    let mut spawned = runtime.spawn(spec).await.unwrap();
    assert_eq!(spawned.port_lease.slot(), 0);
    assert_eq!(spawned.port_lease.base_port(), 56_000);
    assert_eq!(spawned.port_lease.count(), 25);

    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut spawned.exit_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, LaneExitOutcome::Exited { code: 0 });
    spawned.wait_output_drained().await;

    let env_output = spawned
        .output_tail
        .snapshot_utf8_lossy(OutputStream::Stdout);
    let env_map: BTreeMap<&str, &str> = env_output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();

    assert_eq!(env_map.get("ALLOWED_VAR").copied(), Some("present"));
    assert_eq!(env_map.get(FOREMAN_PORT_BASE_ENV).copied(), Some("56000"));
    assert_eq!(env_map.get(FOREMAN_PORT_COUNT_ENV).copied(), Some("25"));
    assert_eq!(
        env_map.get(FOREMAN_LANE_CAP_ENV).copied(),
        Some("v1.payload.sig")
    );
    if let Some(ref key) = leaked_key {
        assert!(
            !env_map.contains_key(key.as_str()),
            "parent env variable {key} leaked into lane environment"
        );
    }

    drop(spawned.port_lease);
    assert_eq!(runtime.port_allocator().allocated_count(), 0);
}

#[tokio::test]
async fn streaming_capture_records_stdout_stderr_and_survives_dropped_receiver() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    let mut spec = sh_spec(
        tmp.path(),
        "printf 'out-line-1\\nout-line-2\\n'; printf 'err-line-1\\n' >&2",
    );
    spec.output_limits = OutputLimits {
        max_chunk_bytes: 8,
        channel_capacity: 64,
        tail_max_bytes: 64,
    };

    let mut spawned = runtime.spawn(spec).await.unwrap();
    let mut streamed_out = Vec::new();
    let mut streamed_err = Vec::new();
    let mut prev_seq: Option<u64> = None;

    while let Some(chunk) = spawned.output_rx.recv().await {
        if let Some(prev) = prev_seq {
            assert!(chunk.seq > prev);
        }
        prev_seq = Some(chunk.seq);
        match chunk.stream {
            OutputStream::Stdout => streamed_out.extend_from_slice(&chunk.bytes),
            OutputStream::Stderr => streamed_err.extend_from_slice(&chunk.bytes),
        }
    }

    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut spawned.exit_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, LaneExitOutcome::Exited { code: 0 });
    spawned.wait_output_drained().await;

    assert_eq!(
        String::from_utf8_lossy(&streamed_out),
        "out-line-1\nout-line-2\n"
    );
    assert_eq!(String::from_utf8_lossy(&streamed_err), "err-line-1\n");
    assert_eq!(
        spawned
            .output_tail
            .snapshot_utf8_lossy(OutputStream::Stdout),
        "out-line-1\nout-line-2\n"
    );
    assert_eq!(
        spawned
            .output_tail
            .snapshot_utf8_lossy(OutputStream::Stderr),
        "err-line-1\n"
    );

    // Emit > 128 KiB (exceeding OS pipe buffer) after dropping output_rx; child must never deadlock.
    let mut flood_spec = sh_spec(
        tmp.path(),
        "i=0; while [ $i -lt 256 ]; do printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'; i=$((i+1)); done; printf 'END_MARKER'",
    );
    flood_spec.output_limits = OutputLimits {
        max_chunk_bytes: 1024,
        channel_capacity: 2,
        tail_max_bytes: 64,
    };

    let flood = runtime.spawn(flood_spec).await.unwrap();
    let mut flood_drained = flood.output_drained;
    let flood_tail = flood.output_tail;
    drop(flood.output_rx);

    let outcome = tokio::time::timeout(Duration::from_secs(5), flood.exit_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, LaneExitOutcome::Exited { code: 0 });
    let _ = flood_drained.wait_for(|done| *done).await;

    let tail = flood_tail.snapshot_utf8_lossy(OutputStream::Stdout);
    assert_eq!(tail.len(), 64);
    assert!(tail.ends_with("END_MARKER"));
    assert!(flood_tail.stats().stdout_tail_truncated);
    assert!(flood_tail.stats().stdout_total_bytes > 128 * 1024);
}

#[tokio::test]
async fn stop_supports_term_kill_and_term_then_kill_escalation() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    let cases = [
        (
            "printf 'READY\\n'; exec sleep 60",
            StopAction::Term,
            libc::SIGTERM,
        ),
        (
            "printf 'READY\\n'; exec sleep 60",
            StopAction::Kill,
            libc::SIGKILL,
        ),
        (
            "trap '' TERM; printf 'READY\\n'; exec sleep 60",
            StopAction::TermThenKill {
                grace: Duration::from_millis(50),
            },
            libc::SIGKILL,
        ),
        (
            "printf 'READY\\n'; exec sleep 60",
            StopAction::TermThenKill {
                grace: Duration::from_secs(10),
            },
            libc::SIGTERM,
        ),
    ];

    for (script, action, expected_signal) in cases {
        let mut lane = runtime.spawn(sh_spec(tmp.path(), script)).await.unwrap();
        let mut guard = ProcessCleanupGuard::new(lane.identity);
        wait_for_stdout_marker(&mut lane.output_rx, "READY").await;

        let outcome =
            tokio::time::timeout(Duration::from_secs(5), runtime.stop(lane.identity, action))
                .await
                .unwrap()
                .unwrap();
        guard.disarm();
        assert_eq!(
            outcome,
            LaneExitOutcome::Signaled {
                signal: expected_signal
            }
        );
        assert_eq!(lane.exit_rx.await.unwrap(), outcome);
    }
}

#[tokio::test]
async fn stop_signals_entire_isolated_process_group() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    let mut lane = runtime
        .spawn(sh_spec(
            tmp.path(),
            "sleep 60 & child=$!; printf \"CHILD=%s\\nREADY\\n\" \"$child\"; wait",
        ))
        .await
        .unwrap();
    let mut guard = ProcessCleanupGuard::new(lane.identity);
    let ready_out = wait_for_stdout_marker(&mut lane.output_rx, "READY").await;

    let grandchild_pid: u32 = ready_out
        .lines()
        .find_map(|line| line.strip_prefix("CHILD="))
        .expect("child pid line present")
        .trim()
        .parse()
        .unwrap();
    let grandchild_start = process_start_time_ns(grandchild_pid).unwrap();
    let grandchild_identity = ProcessIdentity {
        pid: grandchild_pid,
        pgid: lane.identity.pgid,
        start_time_ns: grandchild_start,
    };
    let mut grandchild_guard = ProcessCleanupGuard::new(grandchild_identity);
    let gc_rx = runtime.watch_existing(grandchild_identity).await.unwrap();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.stop(lane.identity, StopAction::Kill),
    )
    .await
    .unwrap()
    .unwrap();
    guard.disarm();
    assert_eq!(
        outcome,
        LaneExitOutcome::Signaled {
            signal: libc::SIGKILL
        }
    );

    let gc_outcome = tokio::time::timeout(Duration::from_secs(5), gc_rx)
        .await
        .expect("grandchild must terminate when process group is killed")
        .unwrap();
    grandchild_guard.disarm();
    #[cfg(target_os = "macos")]
    assert_eq!(
        gc_outcome,
        LaneExitOutcome::Signaled {
            signal: libc::SIGKILL
        }
    );
    #[cfg(not(target_os = "macos"))]
    assert!(matches!(
        gc_outcome,
        LaneExitOutcome::Unknown | LaneExitOutcome::Signaled { .. }
    ));
}

#[tokio::test]
async fn watch_existing_and_stop_reject_pid_reuse_and_missing_processes() {
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    // Spawn an independent child not owned by `runtime` to simulate daemon restart reattachment.
    let mut external = StdChildGuard::new(
        StdCommand::new("/bin/sh")
            .args(["-c", "printf 'READY\\n'; exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_std_marker(external.take_stdout().unwrap(), "READY");

    let pid = external.id();
    let real_start = process_start_time_ns(pid).unwrap();
    let real_identity = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: real_start,
    };
    let stale_identity = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: real_start.wrapping_add(1),
    };

    assert!(matches!(
        runtime.watch_existing(stale_identity).await,
        Err(RuntimeError::PidReused {
            pid: err_pid,
            expected_start_time_ns,
            actual_start_time_ns,
        }) if err_pid == pid
            && expected_start_time_ns == stale_identity.start_time_ns
            && actual_start_time_ns == real_start
    ));

    assert!(matches!(
        runtime.stop(stale_identity, StopAction::Kill).await,
        Err(RuntimeError::PidReused { .. })
    ));
    // Stale stop must NOT have killed the real process.
    verify_process_identity(real_identity).unwrap();

    let watch_rx = runtime.watch_existing(real_identity).await.unwrap();
    let watch_rx2 = runtime.watch_existing(real_identity).await.unwrap();
    external.kill_and_reap();

    let watched_outcome = tokio::time::timeout(Duration::from_secs(5), watch_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(watch_rx2.await.unwrap(), watched_outcome);
    #[cfg(target_os = "macos")]
    assert_eq!(
        watched_outcome,
        LaneExitOutcome::Signaled {
            signal: libc::SIGKILL
        }
    );
    #[cfg(not(target_os = "macos"))]
    assert!(matches!(
        watched_outcome,
        LaneExitOutcome::Unknown | LaneExitOutcome::Signaled { .. }
    ));

    // Reaped process must now report ProcessNotFound.
    assert!(matches!(
        runtime.watch_existing(real_identity).await,
        Err(RuntimeError::ProcessNotFound { pid: err_pid }) if err_pid == pid
    ));
    assert!(matches!(
        runtime.stop(real_identity, StopAction::Term).await,
        Err(RuntimeError::ProcessNotFound { pid: err_pid }) if err_pid == pid
    ));
}

#[tokio::test]
async fn fast_concurrent_exits_leave_zero_zombies_and_drain_supervisor_table() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    let mut handles = Vec::new();
    for code in 0..12 {
        let spawned = runtime
            .spawn(sh_spec(tmp.path(), &format!("exit {code}")))
            .await
            .unwrap();
        handles.push((code, spawned.identity, spawned.exit_rx));
    }

    for (expected_code, identity, exit_rx) in handles {
        let outcome = tokio::time::timeout(Duration::from_secs(5), exit_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            LaneExitOutcome::Exited {
                code: expected_code
            }
        );
        // Reaped direct child must no longer exist in the process table (no zombie left behind).
        assert!(matches!(
            verify_process_identity(identity),
            Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
        ));
    }

    assert_eq!(runtime.supervisor().watched_count(), 0);
}

#[tokio::test]
async fn spawn_validates_privilege_before_allocating_ports() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::new(PortPoolConfig {
        base_port: 58_000,
        stride: 10,
        max_slots: 1,
    })
    .unwrap();

    type PrivCase = (PrivilegeStrategy, fn(&RuntimeError) -> bool);
    let cases: [PrivCase; 3] = [
        (
            PrivilegeStrategy::DropUidGid {
                uid: 0,
                gid: 20,
                supplementary_gids: vec![],
            },
            |e| matches!(e, RuntimeError::PrivilegeDropFailed { .. }),
        ),
        (
            PrivilegeStrategy::SudoOnce {
                target_user: "-u root".to_owned(),
                wrapper_path: None,
                signal_authority: SudoSignalAuthority::default(),
            },
            |e| matches!(e, RuntimeError::InvalidConfig { .. }),
        ),
        (
            PrivilegeStrategy::SudoOnce {
                target_user: "foreman-lane".to_owned(),
                wrapper_path: None,
                signal_authority: SudoSignalAuthority::SudoKill {
                    kill_path: PathBuf::from("relative/kill"),
                },
            },
            |e| matches!(e, RuntimeError::InvalidConfig { .. }),
        ),
    ];

    for (privilege, check) in cases {
        let mut spec = sh_spec(tmp.path(), "true");
        spec.privilege = privilege;
        let err = runtime.spawn(spec).await.unwrap_err();
        assert!(check(&err), "unexpected error {err:?}");
        assert_eq!(runtime.port_allocator().allocated_count(), 0);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_kqueue_detects_external_exit_status_and_drops_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime: Arc<dyn LaneRuntime> = Arc::new(LocalPosixRuntime::with_defaults().unwrap());

    // Direct child exit via LocalPosixRuntime + kqueue
    let spawned = runtime.spawn(sh_spec(tmp.path(), "exit 13")).await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), spawned.exit_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, LaneExitOutcome::Exited { code: 13 });

    // External un-owned process watched via kqueue EVFILT_PROC NOTE_EXITSTATUS
    let (pipe_read, pipe_write) = std::io::pipe().unwrap();
    let mut external = StdChildGuard::new(
        StdCommand::new("/bin/sh")
            .args(["-c", "printf 'READY\\n'; read _line; exit 9"])
            .stdin(Stdio::from(pipe_read))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_std_marker(external.take_stdout().unwrap(), "READY");

    let pid = external.id();
    let identity = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: process_start_time_ns(pid).unwrap(),
    };
    let rx = runtime.watch_existing(identity).await.unwrap();

    // Closing write end unblocks `read` in the external child so it exits with code 9.
    drop(pipe_write);

    let ext_outcome = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ext_outcome, LaneExitOutcome::Exited { code: 9 });
    let status = external.wait_reap();
    assert_eq!(status.code(), Some(9));

    drop(runtime);
}

#[tokio::test]
async fn term_then_kill_escalates_surviving_pgid_members_after_leader_exits() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    // Leader exits 0 immediately on SIGTERM, while its grandchild in the same pgid ignores
    // SIGTERM and holds stdout open. `TermThenKill` must escalate SIGKILL to the survivor.
    let mut lane = runtime
        .spawn(sh_spec(
            tmp.path(),
            "trap 'exit 0' TERM; /bin/sh -c 'trap \"\" TERM; printf \"GC=%s\\nREADY\\n\" \"$$\"; exec sleep 60' & wait",
        ))
        .await
        .unwrap();
    let mut leader_guard = ProcessCleanupGuard::new(lane.identity);

    let ready_out = wait_for_stdout_marker(&mut lane.output_rx, "READY").await;
    let gc_pid: u32 = ready_out
        .lines()
        .find_map(|line| line.strip_prefix("GC="))
        .expect("grandchild pid line present")
        .trim()
        .parse()
        .unwrap();
    let gc_start = process_start_time_ns(gc_pid).unwrap();
    let gc_identity = ProcessIdentity {
        pid: gc_pid,
        pgid: lane.identity.pgid,
        start_time_ns: gc_start,
    };
    let mut gc_guard = ProcessCleanupGuard::new(gc_identity);

    let members_before =
        list_live_pgid_members(lane.identity.pgid, lane.identity.start_time_ns).unwrap();
    assert!(members_before.iter().any(|m| m.pid == gc_pid));

    let stop_outcome = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.stop(
            lane.identity,
            StopAction::TermThenKill {
                grace: Duration::from_millis(50),
            },
        ),
    )
    .await
    .expect("stop must escalate surviving pgid members and return promptly")
    .unwrap();
    leader_guard.disarm();
    gc_guard.disarm();

    assert_eq!(stop_outcome, LaneExitOutcome::Exited { code: 0 });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), &mut lane.exit_rx)
            .await
            .unwrap()
            .unwrap(),
        LaneExitOutcome::Exited { code: 0 }
    );

    // Grandchild must already be dead (no longer live) and stdout pipe must reach EOF.
    assert!(matches!(
        verify_process_identity(gc_identity),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));
    tokio::time::timeout(Duration::from_secs(5), lane.wait_output_drained())
        .await
        .expect("stdout pipe must reach EOF once surviving pgid member is killed");
}

#[tokio::test]
async fn stop_cleans_up_pre_reap_pgid_survivors_when_leader_exited_before_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    // Leader spawns a background grandchild that ignores SIGTERM and holds stdout open, then
    // the leader immediately exits 7 BEFORE `stop()` is ever invoked.
    let mut lane = runtime
        .spawn(sh_spec(
            tmp.path(),
            "/bin/sh -c 'trap \"\" TERM; printf \"GC=%s\\nREADY\\n\" \"$$\"; exec sleep 60' & exit 7",
        ))
        .await
        .unwrap();
    let mut leader_guard = ProcessCleanupGuard::new(lane.identity);

    let ready_out = wait_for_stdout_marker(&mut lane.output_rx, "READY").await;
    let gc_pid: u32 = ready_out
        .lines()
        .find_map(|line| line.strip_prefix("GC="))
        .expect("grandchild pid line present")
        .trim()
        .parse()
        .unwrap();
    let gc_start = process_start_time_ns(gc_pid).unwrap();
    let gc_identity = ProcessIdentity {
        pid: gc_pid,
        pgid: lane.identity.pgid,
        start_time_ns: gc_start,
    };
    let mut gc_guard = ProcessCleanupGuard::new(gc_identity);

    // Wait for leader to exit and be reaped completely BEFORE calling `stop()`.
    let exit_outcome = tokio::time::timeout(Duration::from_secs(5), &mut lane.exit_rx)
        .await
        .unwrap()
        .unwrap();
    leader_guard.disarm();
    assert_eq!(exit_outcome, LaneExitOutcome::Exited { code: 7 });
    assert!(matches!(
        verify_process_identity(lane.identity),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));
    // Grandchild is still alive after leader exited and was reaped.
    verify_process_identity(gc_identity).unwrap();

    let stop_outcome = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.stop(
            lane.identity,
            StopAction::TermThenKill {
                grace: Duration::from_millis(50),
            },
        ),
    )
    .await
    .expect("stop must clean up retained pre-reap pgid survivors promptly")
    .unwrap();
    gc_guard.disarm();
    assert_eq!(stop_outcome, LaneExitOutcome::Exited { code: 7 });

    assert!(matches!(
        verify_process_identity(gc_identity),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));
    tokio::time::timeout(Duration::from_secs(5), lane.wait_output_drained())
        .await
        .expect("stdout pipe must reach EOF once surviving pgid member is killed");

    // Retained exited record is cleared once survivors are stopped.
    assert!(matches!(
        runtime.stop(lane.identity, StopAction::Term).await,
        Err(RuntimeError::ProcessNotFound { .. })
    ));
}

#[tokio::test]
async fn cancelled_stop_term_preserves_exited_record_for_followup_stop_kill() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    let mut lane = runtime
        .spawn(sh_spec(
            tmp.path(),
            "/bin/sh -c 'sleep 60 >/dev/null 2>&1 & p=$!; trap \"printf GOT_TERM\\\\n\" TERM; printf \"GC=%s\\nREADY\\n\" \"$$\"; while :; do wait \"$p\"; done' & exit 5",
        ))
        .await
        .unwrap();
    let mut leader_guard = ProcessCleanupGuard::new(lane.identity);

    let ready_out = wait_for_stdout_marker(&mut lane.output_rx, "READY").await;
    let gc_pid: u32 = ready_out
        .lines()
        .find_map(|line| line.strip_prefix("GC="))
        .expect("grandchild pid line present")
        .trim()
        .parse()
        .unwrap();
    let gc_start = process_start_time_ns(gc_pid).unwrap();
    let gc_identity = ProcessIdentity {
        pid: gc_pid,
        pgid: lane.identity.pgid,
        start_time_ns: gc_start,
    };
    let mut gc_guard = ProcessCleanupGuard::new(gc_identity);

    let exit_outcome = tokio::time::timeout(Duration::from_secs(5), &mut lane.exit_rx)
        .await
        .unwrap()
        .unwrap();
    leader_guard.disarm();
    assert_eq!(exit_outcome, LaneExitOutcome::Exited { code: 5 });

    assert!(verify_process_in_pgid(gc_identity, lane.identity.pgid));
    assert!(!verify_process_in_pgid(
        gc_identity,
        lane.identity.pgid.wrapping_add(1)
    ));

    {
        let stop_term_fut = runtime.stop(lane.identity, StopAction::Term);
        tokio::pin!(stop_term_fut);
        tokio::select! {
            res = &mut stop_term_fut => {
                panic!("stop(Term) completed unexpectedly while survivor trapped SIGTERM: {res:?}");
            }
            _ = wait_for_stdout_marker(&mut lane.output_rx, "GOT_TERM") => {}
        }
    }
    verify_process_identity(gc_identity).unwrap();

    let kill_outcome = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.stop(lane.identity, StopAction::Kill),
    )
    .await
    .expect("follow-up stop(Kill) must terminate surviving grandchild")
    .unwrap();
    gc_guard.disarm();
    assert_eq!(kill_outcome, LaneExitOutcome::Exited { code: 5 });

    assert!(matches!(
        verify_process_identity(gc_identity),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));
    tokio::time::timeout(Duration::from_secs(5), lane.wait_output_drained())
        .await
        .expect("stdout pipe must reach EOF once surviving pgid member is killed");

    assert!(matches!(
        runtime.stop(lane.identity, StopAction::Kill).await,
        Err(RuntimeError::ProcessNotFound { .. })
    ));
}

#[tokio::test]
async fn dropping_runtime_preserves_reaping_and_exit_notification_for_live_lanes() {
    let tmp = tempfile::tempdir().unwrap();

    // Case 1: Drop LocalPosixRuntime while holding SpawnedLane.
    let mut lane = {
        let runtime = LocalPosixRuntime::with_defaults().unwrap();
        runtime
            .spawn(sh_spec(tmp.path(), "printf 'READY\\n'; exec sleep 60"))
            .await
            .unwrap()
    };
    let mut guard1 = ProcessCleanupGuard::new(lane.identity);
    wait_for_stdout_marker(&mut lane.output_rx, "READY").await;

    signal_process_group(lane.identity, libc::SIGTERM).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), &mut lane.exit_rx)
        .await
        .unwrap()
        .expect("exit_rx must not be canceled when LocalPosixRuntime is dropped");
    guard1.disarm();
    assert_eq!(
        outcome,
        LaneExitOutcome::Signaled {
            signal: libc::SIGTERM
        }
    );
    assert!(matches!(
        verify_process_identity(lane.identity),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));

    // Case 2: Destructure exit_rx and drop BOTH LocalPosixRuntime and SpawnedLane while the
    // child is still alive (exercises DrainOwnedThenExit reaper handoff on macOS kqueue).
    let (identity2, exit_rx2) = {
        let runtime = LocalPosixRuntime::with_defaults().unwrap();
        let mut lane2 = runtime
            .spawn(sh_spec(tmp.path(), "printf 'READY\\n'; exec sleep 60"))
            .await
            .unwrap();
        wait_for_stdout_marker(&mut lane2.output_rx, "READY").await;
        (lane2.identity, lane2.exit_rx)
    };
    let mut guard2 = ProcessCleanupGuard::new(identity2);

    signal_process_group(identity2, libc::SIGTERM).unwrap();
    let outcome2 = tokio::time::timeout(Duration::from_secs(5), exit_rx2)
        .await
        .unwrap()
        .expect("exit_rx must still resolve after dropping both runtime and SpawnedLane");
    guard2.disarm();
    assert_eq!(
        outcome2,
        LaneExitOutcome::Signaled {
            signal: libc::SIGTERM
        }
    );
    assert!(matches!(
        verify_process_identity(identity2),
        Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. })
    ));
}

#[tokio::test]
async fn supervisor_tracks_sudo_signal_authority_by_process_identity() {
    let runtime = LocalPosixRuntime::with_defaults().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    let mut child = StdChildGuard::new(
        StdCommand::new("/bin/sh")
            .args(["-c", "read -r _; exit 0"])
            .stdin(Stdio::from(reader))
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let pid = child.id();
    let id = ProcessIdentity {
        pid,
        pgid: pid,
        start_time_ns: process_start_time_ns(pid).unwrap(),
    };
    drop(writer);
    assert!(child.wait_reap().success());
    assert_eq!(
        runtime.supervisor().signal_authority_for(id),
        SignalAuthority::Direct
    );

    let sudo_auth = SignalAuthority::Sudo {
        target_user: "foreman-lane".to_owned(),
        authority: SudoSignalAuthority::SignalHelper {
            helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
        },
    };
    runtime
        .supervisor()
        .register_signal_authority(id, sudo_auth.clone())
        .unwrap();
    assert_eq!(runtime.supervisor().signal_authority_for(id), sudo_auth);

    // Invalid Sudo authority (root / bad username) is rejected.
    let bad_root = SignalAuthority::Sudo {
        target_user: "root".to_owned(),
        authority: SudoSignalAuthority::SignalHelper {
            helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
        },
    };
    assert!(runtime.register_signal_authority(id, bad_root).is_err());

    assert!(matches!(
        runtime.watch_existing(id).await,
        Err(RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. })
    ));
    assert_eq!(
        runtime.supervisor().signal_authority_for(id),
        SignalAuthority::Direct
    );

    // Active owned lane refuses signal authority overwrite.
    let dir = tempfile::tempdir().unwrap();
    let spawned = runtime
        .spawn(sh_spec(dir.path(), "sleep 10"))
        .await
        .unwrap();
    let owned_id = spawned.identity;
    let mut guard = ProcessCleanupGuard::new(owned_id);
    assert!(
        runtime
            .register_signal_authority(owned_id, sudo_auth)
            .is_err()
    );
    let _ = runtime.stop(owned_id, StopAction::Kill).await;
    guard.disarm();

    runtime
        .supervisor()
        .register_signal_authority(id, SignalAuthority::Direct)
        .unwrap();
    assert_eq!(
        runtime.supervisor().signal_authority_for(id),
        SignalAuthority::Direct
    );
}

#[tokio::test]
async fn spawn_spec_stdin_bytes_delivers_payload_and_closes_eof() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = LocalPosixRuntime::with_defaults().unwrap();

    // Oversized stdin_bytes fails validation cleanly before spawning.
    let mut oversized = sh_spec(dir.path(), "cat");
    oversized.stdin_bytes = Some(vec![
        b'x';
        foreman_runtime::runtime::MAX_SPAWN_STDIN_BYTES + 1
    ]);
    assert!(matches!(
        oversized.validate(),
        Err(RuntimeError::InvalidConfig { .. })
    ));

    let payload = b"{\"event\":\"user\",\"message\":{\"content\":\"hello agy\"}}\n".to_vec();
    let mut spec = sh_spec(dir.path(), "cat");
    spec.stdin_bytes = Some(payload.clone());
    let mut spawned = runtime.spawn(spec).await.unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(5), &mut spawned.exit_rx)
        .await
        .expect("stdin EOF must let `cat` exit promptly")
        .unwrap();
    assert_eq!(exit, LaneExitOutcome::Exited { code: 0 });
    spawned.wait_output_drained().await;
    assert_eq!(spawned.output_tail.snapshot(OutputStream::Stdout), payload);
}

#[cfg(target_os = "macos")]
#[path = "support/seatbelt.rs"]
mod seatbelt;
