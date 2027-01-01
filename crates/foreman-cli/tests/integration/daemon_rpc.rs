use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use foreman_contract::schema::{validate_command_error, validate_command_result};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, FrameReader, MAX_CONTROL_FRAME_BYTES, RpcError,
    RpcRequest, RpcResponse, write_json_frame,
};
use foreman_test_support::{ChildGuard, MockUnixRpcServer, TestGitRepo};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::oneshot;

fn foreman_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_foreman"))
}

#[test]
fn doctor_json_reports_roles_file_launch_failures_and_background_launchagent() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let control = home.join("control");
    fs::DirBuilder::new()
        .recursive(true)
        .create(&control)
        .unwrap();
    fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    let server = MockUnixRpcServer::start_at(control.join("foremand.sock"), |op, _| match op {
        "ping" => Ok(json!({"pid": 42})),
        "status" => Ok(json!({
            "github_sync_configured": true,
            "recent_launch_failures": {
                "count": 3,
                "latest_issue": "acme/app#42",
                "latest_at": 1_755_000_000,
                "latest_cause": "workspace_provision_failed: denied"
            }
        })),
        _ => Err(RpcError::new("unknown_op", op)),
    });
    fs::set_permissions(&server.socket_path, fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(target_os = "macos")]
    {
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(
            agents.join("com.vulcancodehq.foreman.foremand.plist"),
            r#"<plist version="1.0"><dict><key>ProcessType</key><string>Background</string></dict></plist>"#,
        ).unwrap();
    }
    let output = Command::new(foreman_bin())
        .env("HOME", &home)
        .arg("--socket")
        .arg(&server.socket_path)
        .args([
            "doctor",
            "--strict",
            "--json",
            "--skip-tailscale",
            "--skip-seatbelt",
            "--run-dir",
        ])
        .arg(control)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    validate_command_result("v2-doctor", &report).unwrap();
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "roles_file" && c["category"] == "roles")
    );
    assert!(
        checks
            .iter()
            .any(|c| { c["name"] == "spotlight_indexing" && c["status"] == "skip" })
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "recent_launch_failures" && c["status"] == "warn")
    );
    #[cfg(target_os = "macos")]
    assert!(checks.iter().any(|c| {
        c["name"] == "launchd_process_type"
            && c["status"] == "warn"
            && c["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(home.to_str().unwrap_or_default()))
            && c["remediation"].as_str().is_some_and(|fix| {
                fix.contains("plutil -replace ProcessType -string Interactive")
                    && fix.contains("launchctl bootout gui/")
                    && fix.contains("launchctl bootstrap gui/")
            })
    }));
}

#[derive(Clone, Copy)]
enum MockBehavior {
    PingStreamAndInspect,
    UnsupportedVersion,
    UnexpectedStreamOnUnary,
    UnaryOkOnStream,
    ImmediateClose,
    RpcErrorEnvelope,
    HoldOpenUntilDrop,
    SlowTrickle,
}

fn spawn_mock_server(
    behavior: MockBehavior,
) -> (
    TempDir,
    PathBuf,
    oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("mock.sock");
    let sock_srv = sock.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = UnixListener::bind(&sock_srv).unwrap();
            let _ = ready_tx.send(());

            if matches!(behavior, MockBehavior::PingStreamAndInspect) {
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        res = listener.accept() => {
                            let Ok((mut stream, _)) = res else { break };
                            tokio::spawn(async move {
                                let mut reader = FrameReader::new();
                                let Ok(Some(req)) = reader
                                    .read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
                                    .await
                                else { return };
                                let op = req.validate().unwrap().to_owned();
                                if op == "events.subscribe" {
                                    if req.params.get("batch_window_ms").is_some() {
                                        let reason = match (req.params["batch_window_ms"].as_u64(), req.params["max_wait_secs"].as_u64()) {
                                            (Some(250), Some(1800)) => "batch_complete",
                                            (Some(0), Some(1)) => "heartbeat_timeout",
                                            _ => return,
                                        };
                                        if reason == "batch_complete" {
                                            let chunk = RpcResponse::stream_chunk(req.id, json!({"seq": 7}));
                                            write_json_frame(&mut stream, &chunk, MAX_CONTROL_FRAME_BYTES).await.unwrap();
                                        }
                                        let done = RpcResponse::stream_done(req.id, json!({"reason":reason}));
                                        write_json_frame(&mut stream, &done, MAX_CONTROL_FRAME_BYTES).await.unwrap();
                                        return;
                                    }
                                    let limit = req.params.get("limit").and_then(Value::as_u64).unwrap_or(2);
                                    for seq in 1..=limit {
                                        let chunk = RpcResponse::stream_chunk(
                                            req.id,
                                            json!({
                                                "seq": seq,
                                                "repo": "acme/app",
                                                "event": { "type": "notice_emitted", "seq": seq }
                                            }),
                                        );
                                        let _ = write_json_frame(&mut stream, &chunk, MAX_CONTROL_FRAME_BYTES).await;
                                    }
                                    let done = RpcResponse::stream_done(
                                        req.id,
                                        json!({ "last_seq": limit, "sent": limit, "reason": "limit_reached" }),
                                    );
                                    let _ = write_json_frame(&mut stream, &done, MAX_CONTROL_FRAME_BYTES).await;
                                    return;
                                }
                                let resp = match op.as_str() {
                                    "ping" => {
                                        assert_eq!(req.params, json!({}));
                                        RpcResponse::ok(req.id, json!({ "version": "0.1.0", "pid": 42, "uptime_secs": 3 }))
                                    }
                                    "status" => RpcResponse::ok(
                                        req.id,
                                        json!({
                                            "repos": vec![json!({ "repo": "acme/app", "pad": "x".repeat(4096) }); 32],
                                            "lanes": [],
                                            "open_notices": [],
                                            "event_cursor": 1,
                                            "uptime_secs": 5
                                        }),
                                    ),
                                    "launch" | "resume" => RpcResponse::ok(
                                        req.id,
                                        json!({ "echo_params": req.params }),
                                    ),
                                    other => RpcResponse::err(req.id, RpcError::new("unknown_op", other)),
                                };
                                let _ = write_json_frame(&mut stream, &resp, MAX_CONTROL_FRAME_BYTES).await;
                            });
                        }
                    }
                }
                return;
            }

            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            if matches!(behavior, MockBehavior::ImmediateClose) {
                drop(stream);
                return;
            }
            let mut reader = FrameReader::new();
            let Ok(Some(req)) = reader
                .read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
                .await
            else {
                return;
            };

            match behavior {
                MockBehavior::PingStreamAndInspect | MockBehavior::ImmediateClose => unreachable!(),
                MockBehavior::UnsupportedVersion => {
                    let raw = serde_json::to_vec(
                        &json!({ "v": 99, "id": req.id, "ok": true, "result": {} }),
                    )
                    .unwrap();
                    let len = u32::try_from(raw.len()).unwrap();
                    let _ = stream.write_all(&len.to_be_bytes()).await;
                    let _ = stream.write_all(&raw).await;
                    let _ = stream.flush().await;
                }
                MockBehavior::UnexpectedStreamOnUnary => {
                    let resp = RpcResponse::stream_chunk(req.id, json!({ "seq": 1 }));
                    let _ = write_json_frame(&mut stream, &resp, MAX_CONTROL_FRAME_BYTES).await;
                }
                MockBehavior::UnaryOkOnStream => {
                    let resp = RpcResponse::ok(req.id, json!({ "unexpected": true }));
                    let _ = write_json_frame(&mut stream, &resp, MAX_CONTROL_FRAME_BYTES).await;
                }
                MockBehavior::RpcErrorEnvelope => {
                    let resp = RpcResponse::err(
                        req.id,
                        RpcError::with_retry_at("rate_limited", "backoff", 1_800_000_000),
                    );
                    let _ = write_json_frame(&mut stream, &resp, MAX_CONTROL_FRAME_BYTES).await;
                }
                MockBehavior::HoldOpenUntilDrop => {
                    let _ = stop_rx.await;
                }
                MockBehavior::SlowTrickle => {
                    let payload = serde_json::to_vec(&RpcResponse::ok(req.id, json!({ "ok": true })))
                        .unwrap();
                    let mut frame = Vec::with_capacity(4 + payload.len());
                    frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
                    frame.extend_from_slice(&payload);
                    let mut ticker = tokio::time::interval(Duration::from_millis(12));
                    for byte in frame {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            _ = ticker.tick() => {
                                if stream.write_all(&[byte]).await.is_err() {
                                    break;
                                }
                                let _ = stream.flush().await;
                            }
                        }
                    }
                }
            }
        });
    });

    ready_rx.blocking_recv().unwrap();
    (dir, sock, stop_tx, handle)
}

#[test]
fn socket_env_precedence_command_empty_args_and_streaming_events() {
    let (_dir, sock, stop_tx, srv) = spawn_mock_server(MockBehavior::PingStreamAndInspect);

    let out = Command::new(foreman_bin())
        .env("FOREMAN_SOCKET", &sock)
        .args(["ping", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["pid"],
        42
    );

    let out = Command::new(foreman_bin())
        .env_remove("FOREMAN_SOCKET")
        .env_remove("XDG_STATE_HOME")
        .env_remove("HOME")
        .env("FOREMAN_DAEMON_SOCKET", &sock)
        .args(["ping"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let out = Command::new(foreman_bin())
        .env("FOREMAN_SOCKET", &sock)
        .args(["ping"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let human_ping = String::from_utf8(out.stdout).unwrap();
    assert!(human_ping.contains("version=0.1.0"));
    assert!(human_ping.contains("pid=42"));
    assert!(human_ping.contains("uptime=3s"));

    let out = Command::new(foreman_bin())
        .arg("--socket")
        .arg(&sock)
        .args([
            "launch",
            "acme/app",
            "11",
            "--command",
            "/bin/true",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["echo_params"]["command"], "/bin/true");
    assert_eq!(val["echo_params"]["args"], json!([]));

    let out = Command::new(foreman_bin())
        .arg("--socket")
        .arg(&sock)
        .args([
            "resume",
            "acme/app",
            "11",
            "--command",
            "/bin/true",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["echo_params"]["command"], "/bin/true");
    assert_eq!(val["echo_params"]["args"], json!([]));

    let out = Command::new(foreman_bin())
        .arg("--socket")
        .arg(&sock)
        .env("FOREMAN_SOCKET", "/nonexistent/ignored.sock")
        .args([
            "events", "acme/app", "--since", "0", "--limit", "2", "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(serde_json::from_str::<Value>(lines[0]).unwrap()["seq"], 1);
    assert_eq!(serde_json::from_str::<Value>(lines[1]).unwrap()["seq"], 2);

    let out = Command::new(foreman_bin())
        .arg("--socket")
        .arg(&sock)
        .args(["events", "acme/app", "--limit", "2"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let human = std::str::from_utf8(&out.stdout).unwrap();
    assert_eq!(human.lines().count(), 2);
    assert!(human.contains("[seq=1] acme/app notice_emitted"));
    assert!(human.contains("[seq=2] acme/app notice_emitted"));

    for (overrides, stdout) in [
        (&[][..], "{\"seq\":7}\n"),
        (&["--batch-ms", "0", "--max-wait-secs", "1"][..], ""),
    ] {
        let out = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&sock)
            .args(["events", "acme/app", "--wait-batch", "--json"])
            .args(overrides)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(EXIT_OK));
        assert_eq!(out.stdout, stdout.as_bytes());
    }

    // Unary stdout BrokenPipe exits cleanly with 0 and empty stderr.
    let mut unary_child = ChildGuard::new(
        Command::new(foreman_bin())
            .arg("--socket")
            .arg(&sock)
            .args(["status", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut unary_reader = BufReader::new(unary_child.as_mut().unwrap().stdout.take().unwrap());
    let mut first = String::new();
    let _ = unary_reader.read_line(&mut first);
    drop(unary_reader);
    let unary_out = unary_child.wait_with_output().unwrap();
    assert_eq!(unary_out.status.code(), Some(EXIT_OK));
    assert!(unary_out.stderr.is_empty());

    let _ = stop_tx.send(());
    srv.join().unwrap();
}

#[test]
fn protocol_errors_deadlines_and_missing_socket_env_exit_2_with_command_error_json() {
    let missing_dir = TempDir::new().unwrap();
    let out = Command::new(foreman_bin())
        .arg("--socket")
        .arg(missing_dir.path().join("missing.sock"))
        .args(["ping", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR));
    validate_command_error(&serde_json::from_slice(&out.stdout).unwrap()).unwrap();
    assert!(!out.stderr.is_empty());

    // Missing HOME and XDG_STATE_HOME (or relative paths) fails closed with exit 2.
    let out = Command::new(foreman_bin())
        .env_remove("FOREMAN_SOCKET")
        .env("XDG_STATE_HOME", "relative/xdg")
        .env_remove("HOME")
        .args(["ping", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR));
    validate_command_error(&serde_json::from_slice(&out.stdout).unwrap()).unwrap();
    assert!(!out.stderr.is_empty());

    let cases: &[(&str, MockBehavior, &[&str], Option<&str>)] = &[
        (
            "unsupported_version",
            MockBehavior::UnsupportedVersion,
            &["ping", "--json"],
            None,
        ),
        (
            "unexpected_stream",
            MockBehavior::UnexpectedStreamOnUnary,
            &["ping", "--json"],
            None,
        ),
        (
            "unary_ok_on_stream",
            MockBehavior::UnaryOkOnStream,
            &["events", "--json"],
            None,
        ),
        (
            "daemon_disconnect_on_stream",
            MockBehavior::ImmediateClose,
            &["events", "--json"],
            None,
        ),
        (
            "rpc_error",
            MockBehavior::RpcErrorEnvelope,
            &["ping", "--json"],
            None,
        ),
        (
            "unary_timeout",
            MockBehavior::HoldOpenUntilDrop,
            &["ping", "--json"],
            Some("50"),
        ),
        (
            "slow_trickle_deadline",
            MockBehavior::SlowTrickle,
            &["ping", "--json"],
            Some("40"),
        ),
    ];

    for &(label, behavior, cli_args, timeout_ms) in cases {
        let (_dir, sock, release_tx, srv) = spawn_mock_server(behavior);
        let mut cmd = Command::new(foreman_bin());
        cmd.arg("--socket").arg(&sock);
        if let Some(ms) = timeout_ms {
            cmd.args(["--timeout-ms", ms]);
        }
        cmd.args(cli_args);

        let out = cmd.output().unwrap();
        let _ = release_tx.send(());
        srv.join().unwrap();

        assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR), "case={label}");
        let err_json: Value = serde_json::from_slice(&out.stdout).unwrap();
        validate_command_error(&err_json).unwrap();
        assert_eq!(err_json["exit"], EXIT_USAGE_OR_ERROR);
        assert!(!out.stderr.is_empty(), "case={label}");
    }
}

#[test]
fn tracker_errors_emit_coded_command_error_json_with_the_matching_exit_status()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockUnixRpcServer::start("tracker-error.sock", |_, params| {
        let code = params["repo"].as_str().unwrap().trim_start_matches("acme/");
        Err(RpcError::new(code, "refused"))
    });
    for (code, exit) in [
        ("conflict", EXIT_FINDINGS),
        ("rate_limited", EXIT_USAGE_OR_ERROR),
    ] {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["rearm", &format!("acme/{code}"), "--json"])
            .output()?;
        assert_eq!(output.status.code(), Some(exit), "{code}");
        let body: Value = serde_json::from_slice(&output.stdout)?;
        validate_command_error(&body)?;
        assert_eq!(body["exit"], exit, "{code}");
        assert_eq!(body["code"], code);
        assert!(!output.stderr.is_empty(), "{code}");
    }
    Ok(())
}

#[test]
fn status_shows_advisory_main_health_and_exits_zero() {
    let commit = |letter: &str| letter.repeat(40);
    let status = json!({
        "repos": [
            {
                "repo": "acme/red",
                "default_branch": "trunk",
                "main_health": {
                    "latest": {"commit": commit("c"), "status": "pending"},
                    "last_completed": {
                        "commit": commit("b"), "status": "failed", "kind": "source",
                        "incident": null, "recovered": null,
                    },
                    "release": {
                        "latest": {"commit": commit("c"), "status": "none"},
                        "last_completed": null,
                    },
                },
            },
            {
                "repo": "acme/unproven",
                "default_branch": "main",
                "main_health": {
                    "latest": {"commit": commit("c"), "status": "passed"},
                    "last_completed": {
                        "commit": commit("c"), "status": "passed", "kind": "source",
                        "incident": {"commit": commit("a")}, "recovered": null,
                    },
                    "release": {
                        "latest": {"commit": commit("c"), "status": "passed"},
                        "last_completed": {
                            "commit": commit("c"), "status": "passed", "kind": "release",
                            "incident": {"commit": commit("b")}, "recovered": null,
                        },
                    },
                },
            },
            {"repo": "acme/unknown", "default_branch": "main"},
        ],
        "lanes": [], "open_notices": [], "event_cursor": 1, "uptime_secs": 5,
    });
    let reply = status.clone();
    let server = MockUnixRpcServer::start("status.sock", move |_, _| Ok(reply.clone()));
    let run = |flags: &[&str]| {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .arg("status")
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(EXIT_OK), "{flags:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let printed: Value = serde_json::from_str(&run(&["--json"])).unwrap();
    assert_eq!(printed, status);
    let human = run(&[]);
    assert_eq!(
        human.lines().skip(1).collect::<Vec<_>>(),
        [
            "  acme/red trunk health (advisory): latest pending ccccccc, last completed failed bbbbbbb; release: latest none ccccccc",
            "  acme/unproven main health (advisory): latest passed ccccccc, last completed passed ccccccc, open failure aaaaaaa; release: latest passed ccccccc, last completed passed ccccccc, open failure bbbbbbb",
        ]
    );
}

#[test]
fn launch_timeout_reports_unknown_outcome_and_the_lane_inspection_command()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, sock, release_tx, server) = spawn_mock_server(MockBehavior::HoldOpenUntilDrop);
    let output = Command::new(foreman_bin())
        .arg("--socket")
        .arg(sock)
        .args([
            "launch",
            "acme/app",
            "1",
            "2",
            "--timeout-ms",
            "50",
            "--json",
        ])
        .output();
    let _ = release_tx.send(());
    assert!(server.join().is_ok());
    let output = output?;
    assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR));
    let body: Value = serde_json::from_slice(&output.stdout)?;
    validate_command_error(&body)?;
    let error = body["error"].as_str().ok_or("missing launch error")?;
    assert!(error.contains("outcome is unknown"));
    assert!(error.contains("foreman lanes acme/app --all"));
    Ok(())
}

#[test]
fn notify_ack_accepts_every_notice_id_in_preview_and_live_mode()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockUnixRpcServer::start("notice.sock", |op, params| {
        if op != "notice.ack" {
            return Err(RpcError::new("unknown_op", op));
        }
        Ok(
            json!({"notice_id": params["notice_id"], "acknowledged": true, "dry_run": params["dry_run"]}),
        )
    });
    for id in ["notice-abc", "wake-def", "founder-notice:blocked-step:ghi"] {
        for dry_run in [true, false] {
            let mut command = Command::new(foreman_bin());
            command
                .arg("--socket")
                .arg(&server.socket_path)
                .args(["notify", "--ack", id, "--json"]);
            if dry_run {
                command.arg("--dry-run");
            }
            let output = command.output()?;
            assert_eq!(
                output.status.code(),
                Some(EXIT_OK),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let result = serde_json::from_slice::<Value>(&output.stdout)?;
            validate_command_result("notify", &result)?;
            assert_eq!(
                result,
                json!({
                    "notice_id": id, "acknowledged": true, "dry_run": dry_run
                })
            );
        }
    }
    Ok(())
}

#[test]
fn host_routes_list_summaries_and_confirm_full_entries() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = TempDir::new()?;
    let routes = |args: &[&str], exit: i32| -> Result<Value, Box<dyn std::error::Error>> {
        let output = Command::new(foreman_bin())
            .env("HOME", cwd.path())
            .args(["routes", "--host", "codex", "--json", "--cwd"])
            .arg(cwd.path())
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(exit));
        let result: Value = serde_json::from_slice(&output.stdout)?;
        validate_command_result("v2-routes", &result)?;
        Ok(result)
    };

    let listing = routes(&[], EXIT_OK)?;
    let rows = listing["routes"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["available"] == true));
    for row in rows {
        assert!(row["summary"].as_str().is_some_and(|text| !text.is_empty()));
        let has_fix = row["available"] == false;
        assert_eq!(row["fix"].is_string(), has_fix);
        assert_eq!(
            row.as_object().unwrap().len(),
            5 + usize::from(has_fix),
            "unexpected fields in listing row: {row}",
        );
    }

    let confirmation = routes(&["--route", "issue"], EXIT_FINDINGS)?;
    let selected = confirmation["routes"].as_array().unwrap();
    assert_eq!(selected.len(), 1);
    let entry = &selected[0];
    let summary = rows.iter().find(|row| row["id"] == "issue").unwrap();
    for field in ["id", "kind", "available", "source", "summary", "fix"] {
        assert_eq!(entry[field], summary[field], "{field}");
    }
    for field in [
        "workflow",
        "owner",
        "target",
        "handoff",
        "handoff_repo_only",
        "writes",
        "invoke",
    ] {
        assert!(entry[field].is_string(), "{field}");
    }
    Ok(())
}

#[test]
fn refine_brief_outputs_match_the_command_schema() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let draft_path = dir.path().join("state/drafts/1.md");
    let context_path = draft_path.with_extension("ctx.json");
    let context = brief_context(&"a".repeat(40));
    let brief_draft_path = draft_path.clone();
    let server = MockUnixRpcServer::start("refine.sock", move |op, params| match op {
        "refine.brief" if params["issue"] == 2 => Ok(json!({
            "action": "refused", "issue": 2, "reasons": ["not refinable"]
        })),
        "refine.brief" => {
            let issue = &params["issue"];
            let mut brief = json!({
                "version": 1, "repo": "acme/app", "draft_path": brief_draft_path,
                "issue": {"number": issue, "title": "Work", "state": "open"},
                "main": "a".repeat(40), "truncated": false,
                "lane": {"base": "b".repeat(40)},
                "blockers": [
                    {"kind": "local", "issue": 3, "title": "Setup", "state": "closed"},
                    {"kind": "external", "issue": 4, "repo": "acme/core", "state": "open"}
                ],
                "running": [{"issue": 5, "pr": 10}],
                "unlinked_prs": [{"pr": 11, "files": ["app.rs"]}],
                "instructions": "Draft the issue", "template": "## Goal"
            });
            if issue == 3 {
                brief["visual_qa"] = json!({"scenario_dir": "docs/scenarios", "scenarios": []});
            }
            let mut response = json!({
                "action": "brief", "issue": issue, "brief": brief
            });
            if issue != 4 {
                response["checkout_path"] = json!("/checkout");
                response["context"] = context.clone();
                response["assignments"] = json!({
                    "drafter": "Draft {{brief_path}}",
                    "verifier": "Verify {{brief_path}}",
                    "correction": "Correct {{brief_path}}"
                });
            }
            Ok(response)
        }
        _ => Err(RpcError::new("unknown_op", op)),
    });
    for (issue, to_file, exit) in [
        ("4", false, EXIT_OK),
        ("4", true, EXIT_USAGE_OR_ERROR),
        ("1", false, EXIT_OK),
        ("1", true, EXIT_OK),
        ("3", true, EXIT_OK),
        ("2", true, EXIT_FINDINGS),
    ] {
        let brief_path = dir.path().join(format!("{issue}.md"));
        let mut command = Command::new(foreman_bin());
        command
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["--json", "refine", "acme/app", issue]);
        if to_file {
            command.arg("--brief-file").arg(&brief_path);
        }
        let output = command.output()?;
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if exit == EXIT_USAGE_OR_ERROR {
            assert!(!brief_path.try_exists()?);
            continue;
        }
        let mut result: Value = serde_json::from_slice(&output.stdout)?;
        validate_command_result("refine", &result)?;
        if to_file && exit == EXIT_OK {
            assert_eq!(result["brief_path"], brief_path.to_str().unwrap());
            assert_eq!(result["base"], "b".repeat(40));
            assert_eq!(result["validate_visual"], issue == "3", "validate_visual");
            let receipt = result.as_object_mut().unwrap();
            receipt.remove("validate_visual");
            assert_eq!(receipt.remove("context_path"), Some(json!(context_path)));
            let mode = fs::metadata(&context_path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mut expected = brief_context(&"a".repeat(40));
            let leftover = fs::read(&draft_path).ok();
            expected["initial_draft_sha256"] = json!(leftover.map(|bytes| sha256_hex(&bytes)));
            let written: Value = serde_json::from_slice(&fs::read(&context_path)?)?;
            assert_eq!(written, expected);
            fs::write(&draft_path, "earlier attempt")?;
            for role in ["drafter", "verifier", "correction"] {
                let expected = dir.path().join(format!("{issue}.{role}.md"));
                assert_eq!(
                    receipt.remove(&format!("{role}_assignment_path")),
                    Some(json!(expected))
                );
                assert!(expected.is_file());
            }
            validate_command_result("refine", &result)?;
        }
    }
    Ok(())
}

const OFFLINE_ISSUE_BODY: &str =
    "## Goal\nLoad.\n\n## Done when\n- [ ] It loads.\n\n## Choices made\n- Keep the format.\n";

fn brief_context(main: &str) -> Value {
    json!({
        "repo": "acme/app", "issue": 1, "issue_type": "Bug", "body": OFFLINE_ISSUE_BODY,
        "body_revision": sha256_hex(OFFLINE_ISSUE_BODY.as_bytes()), "main": main,
        "design": false, "visual_qa": null, "unsupported_commands": ["docker *"],
        "initial_draft_sha256": null
    })
}

fn offline_draft(base: &str, extra_choices: &str, touches: &str) -> String {
    format!(
        "## Choices made\n- Keep the format.\n- Refinement path: bug\n- Callers: none (isolated loader)\n{extra_choices}- Done-when coverage:\n  - Item 1: the loader\n\n## Foreman\n```yaml\nlane:\n  base: \"{base}\"\n  touches: [{touches}]\n  reads: []\n  resources: []\n  run_surface: none\n```\n"
    )
}

#[test]
fn validate_draft_checks_offline_and_defers_live_checks() -> Result<(), Box<dyn std::error::Error>>
{
    let repo = TestGitRepo::empty();
    for path in [
        "docs/a.md",
        "docs/deep/b.md",
        ".github/workflows/ci.yml",
        ":notes",
    ] {
        repo.write_file(path, b"text");
    }
    let main = repo.commit_all("initial");
    fs::remove_file(repo.work_dir.join("docs/a.md"))?;
    repo.write_file("only-in-working-copy.md", b"text");
    let absent = format!("abcdef1{}", "0".repeat(33));
    for name in ["abcdef1", &absent] {
        repo.git(&["update-ref", &format!("refs/{name}"), &main]);
    }
    let checkout = repo.work_dir.to_str().ok_or("UTF-8 checkout")?;

    let dir = TempDir::new()?;
    let [context, unknown, short, broken, draft] = [
        "c.json",
        "unknown.json",
        "short.json",
        "broken.json",
        "d.md",
    ]
    .map(|name| dir.path().join(name));
    fs::write(&context, brief_context(&main).to_string())?;
    fs::write(&unknown, brief_context(&absent).to_string())?;
    fs::write(&short, brief_context("abcdef1").to_string())?;
    fs::write(&broken, "{\"repo\": 1}")?;
    let run = |context: &Path, draft: &Path, checkout: &str| {
        Command::new(foreman_bin())
            .env("FOREMAN_SOCKET", dir.path().join("absent.sock"))
            .args(["--json", "refine", "validate-draft", "--checkout", checkout])
            .arg("--brief")
            .arg(context)
            .arg("--draft")
            .arg(draft)
            .output()
    };
    let plan = "- Evidence plan (bug): the loader test fails first\n- New file: `new.md`\n";
    let valid = offline_draft(
        &main,
        plan,
        "docs, docs/a.md, docs/deep/b.md, new.md, ':notes'",
    );
    let architecture = offline_draft(&main, ARCHITECTURE_PLAN, "docs/a.md")
        .replace("path: bug", "path: architecture");
    let flawed = offline_draft(
        &main,
        "- Run docker build.\n",
        "only-in-working-copy.md, .github/workflows/ci.yml",
    );
    for (name, context, text, findings, warnings) in [
        ("valid", &context, valid.clone(), &[][..], &[][..]),
        (
            "independent defects",
            &context,
            format!("{flawed}\n## Goal\nLoad faster.\n"),
            &["Evidence plan (bug)", "Goal", "lane-path-missing"],
            &["workflow-founder-push", "unsupported-command"],
        ),
        (
            "open question and a missing read",
            &context,
            valid.replace("reads: []", "reads: [absent.md]")
                + "\n## Open questions\n- Which cache?\n",
            &["open questions: ", "lane-path-missing"],
            &[],
        ),
        (
            "unparsed",
            &context,
            "## Choices made\n".to_owned(),
            &["Choices made", "Foreman", "yaml"],
            &[],
        ),
        ("no commit", &unknown, valid, &[], &["lane-path-unverified"]),
        ("architecture", &context, architecture.clone(), &[], &[]),
        (
            "architecture with bare callers",
            &context,
            architecture.replace(REASONED_CALLERS, BARE_CALLERS),
            &["architecture needs Callers:"],
            &[],
        ),
    ] {
        fs::write(&draft, text)?;
        let output = run(context, &draft, checkout)?;
        let exit = [EXIT_FINDINGS, EXIT_OK][usize::from(findings.is_empty())];
        assert_eq!(output.status.code(), Some(exit), "{name}: {output:?}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        validate_command_result("refine", &result)?;
        assert_eq!(result["valid"], findings.is_empty(), "{name}");
        for (field, expected) in [("findings", findings), ("warnings", warnings)] {
            let actual = result[field].as_array().ok_or(field)?;
            assert_eq!(actual.len(), expected.len(), "{name}: {actual:?}");
            for text in expected {
                let mut found = actual.iter().filter_map(Value::as_str);
                assert!(found.any(|entry| entry.contains(text)), "{name}: {text}");
            }
        }
        assert_ne!(result["deferred_checks"], json!([]), "{name}");
    }

    let missing = dir.path().join("missing");
    let missing_dir = missing.to_str().ok_or("UTF-8 path")?;
    let plain_dir = dir.path().to_str().ok_or("UTF-8 path")?;
    let git_dir = repo.work_dir.join(".git");
    let git_dir = git_dir.to_str().ok_or("UTF-8 path")?;
    let [fake, nested] = [dir.path().join("fake"), repo.work_dir.join("nested")];
    for path in [&fake, &nested] {
        fs::create_dir_all(path.join(".git"))?;
    }
    let [fake, nested] = [&fake, &nested].map(|path| path.to_string_lossy());
    for (name, context, draft, checkout) in [
        ("malformed brief", &broken, &draft, checkout),
        ("abbreviated commit", &short, &draft, checkout),
        ("missing brief", &missing, &draft, checkout),
        ("missing draft", &context, &missing, checkout),
        ("relative checkout", &context, &draft, "work"),
        ("missing checkout", &context, &draft, missing_dir),
        ("not a checkout", &context, &draft, plain_dir),
        ("Git directory", &context, &draft, git_dir),
        ("fake .git", &context, &draft, &fake),
        ("fake .git in a repository", &context, &draft, &nested),
    ] {
        let output = run(context, draft, checkout)?;
        assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{name}");
    }
    Ok(())
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

const DRAFT_PLAN: &str = "- Evidence plan (bug): the loader test fails first\n";
const ARCHITECTURE_PLAN: &str = "- Evidence plan (bug): the loader test fails first\n- Evidence plan (risky change): the loader test\n- Usage sketch:\n  ```\n  load()\n  ```\n- Settled by: AGENTS.md\n- Commit boundary: none (read-only)\n";
const REASONED_CALLERS: &str = "- Callers: none (isolated loader)\n";
const BARE_CALLERS: &str = "- Callers: none\n";

struct BoundDraft {
    repo: TestGitRepo,
    _dir: TempDir,
    root: PathBuf,
    draft: PathBuf,
    context: PathBuf,
    original: String,
    digest: String,
}

impl BoundDraft {
    fn new() -> std::io::Result<Self> {
        let repo = TestGitRepo::empty();
        repo.write_file("docs/a.md", b"text");
        let main = repo.commit_all("initial");
        let dir = TempDir::new()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir(root.join("state"))?;
        let draft = root.join("state/1.md");
        let context = draft.with_extension("ctx.json");
        let original = offline_draft(&main, DRAFT_PLAN, "docs/a.md");
        fs::write(&draft, &original)?;
        fs::write(&context, brief_context(&main).to_string())?;
        Ok(Self {
            digest: sha256_hex(original.as_bytes()),
            repo,
            _dir: dir,
            root,
            draft,
            context,
            original,
        })
    }

    fn bound(&self) -> [Option<&Path>; 3] {
        [&self.draft, &self.context, &self.repo.work_dir].map(|path| Some(path.as_path()))
    }

    fn command(
        &self,
        bound: [Option<&Path>; 3],
        args: &[&str],
        stdin: &[u8],
    ) -> std::io::Result<Command> {
        let input = self.root.join("stdin");
        fs::write(&input, stdin)?;
        let mut command = Command::new(foreman_bin());
        command
            .env("FOREMAN_SOCKET", self.root.join("absent.sock"))
            .args(["--json", "refine", "patch-draft"])
            .args(args)
            .stdin(fs::File::open(&input)?);
        let variables = ["DRAFT_PATH", "BRIEF_CONTEXT", "CHECKOUT"];
        for (variable, path) in variables.into_iter().zip(bound) {
            let variable = format!("FOREMAN_VERIFIER_{variable}");
            match path {
                Some(path) => command.env(variable, path),
                None => command.env_remove(variable),
            };
        }
        Ok(command)
    }

    fn patch(&self, edits: &str) -> std::io::Result<std::process::Output> {
        let args = ["--expect-sha256", &self.digest];
        self.command(self.bound(), &args, edits.as_bytes())?
            .output()
    }

    fn inode(&self) -> std::io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::metadata(&self.draft)?.ino())
    }

    fn entries(&self) -> std::io::Result<Vec<std::ffi::OsString>> {
        let mut names = fs::read_dir(self.root.join("state"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        names.sort();
        Ok(names)
    }
}

fn draft_edit(old: &str, new: &str) -> String {
    json!({"edits": [{"old": old, "new": new}]}).to_string()
}

fn cache_edit() -> String {
    draft_edit("the loader\n", "the loader and its cache\n")
}

#[test]
fn patch_draft_refuses_unsafe_input_and_paths() -> TestResult {
    let world = BoundDraft::new()?;
    let state = world.root.join("state");
    let [linked, dangling, fifo, folder, other] =
        ["linked", "dangling", "fifo", "folder", "other"].map(|name| state.join(name));
    symlink(&world.draft, &linked)?;
    symlink(state.join("absent.md"), &dangling)?;
    foreman_test_support::create_fifo(&fifo)?;
    fs::create_dir(&folder)?;
    fs::write(&other, &world.original)?;
    for path in [&linked, &dangling, &fifo, &folder, &other] {
        fs::copy(&world.context, path.with_extension("ctx.json"))?;
    }
    let linked_parent = world.root.join("linked-state");
    symlink(&state, &linked_parent)?;
    let before = world.entries()?;
    let good = cache_edit();
    let bound = world.bound();
    let refuses =
        |name: &str, bound: [Option<&Path>; 3], args: &[&str], stdin: &[u8]| -> TestResult {
            let output = world.command(bound, args, stdin)?.output()?;
            assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{name}");
            assert_eq!(fs::read_to_string(&world.draft)?, world.original, "{name}");
            assert_eq!(world.entries()?, before, "{name}");
            Ok(())
        };

    let expect = ["--expect-sha256", world.digest.as_str()];
    let [stale, upper] = ["0".repeat(64), world.digest.to_uppercase()];
    let other_text = other.to_str().ok_or("UTF-8 path")?;
    let positional = [expect[0], expect[1], other_text];
    let flag = [expect[0], expect[1], "--draft", other_text];
    for (name, args) in [
        ("positional path", &positional[..]),
        ("draft flag", &flag),
        ("no digest", &[]),
        ("stale digest", &[expect[0], &stale]),
        ("malformed digest", &[expect[0], &upper]),
    ] {
        refuses(name, bound, args, good.as_bytes())?;
    }

    let huge = format!("{good}{}", " ".repeat(1024 * 1024));
    let grown = draft_edit("the loader\n", &"x".repeat(1024 * 1024 - 100));
    let unknown = good.replace("\"edits\"", "\"draft\":\"/tmp/x\",\"edits\"");
    for (name, stdin) in [
        ("oversized stdin", huge.as_bytes()),
        ("oversized draft", grown.as_bytes()),
        (
            "invalid UTF-8",
            b"{\"edits\":[{\"old\":\"\xff\",\"new\":\"\"}]}",
        ),
        ("path on stdin", unknown.as_bytes()),
        ("no edits", b"{\"edits\":[]}"),
        ("ambiguous edit", draft_edit("- ", "* ").as_bytes()),
        (
            "absent text",
            draft_edit("not in the draft", "x").as_bytes(),
        ),
    ] {
        refuses(name, bound, &expect, stdin)?;
    }

    let [up, through_link] = [&state.join("../state"), &linked_parent].map(|dir| dir.join("1.md"));
    for (name, path) in [
        ("relative", Path::new("state/1.md")),
        ("parent component", &up),
        ("symlinked parent", &through_link),
        ("symlinked draft", &linked),
        ("dangling draft", &dangling),
        ("FIFO", &fifo),
        ("directory", &folder),
    ] {
        let context = path.with_extension("ctx.json");
        let bound = [Some(path), Some(context.as_path()), bound[2]];
        refuses(name, bound, &expect, good.as_bytes())?;
    }
    let foreign = other.with_extension("ctx.json");
    for (name, bound) in [
        ("no draft", [None, bound[1], bound[2]]),
        ("no context", [bound[0], None, bound[2]]),
        ("no checkout", [bound[0], bound[1], None]),
        ("another context", [bound[0], Some(&foreign), bound[2]]),
        ("not a checkout", [bound[0], bound[1], Some(&world.root)]),
    ] {
        refuses(name, bound, &expect, good.as_bytes())?;
    }

    fs::set_permissions(&state, fs::Permissions::from_mode(0o500))?;
    let unwritable = world.patch(&good);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    if !nix::unistd::geteuid().is_root() {
        assert_eq!(unwritable?.status.code(), Some(EXIT_USAGE_OR_ERROR));
        assert_eq!(fs::read_to_string(&world.draft)?, world.original);
        assert_eq!(world.entries()?, before);
    }
    Ok(())
}

#[test]
fn patch_draft_publishes_only_a_valid_edit_of_the_expected_draft() -> TestResult {
    let world = BoundDraft::new()?;
    let before = world.entries()?;
    let inode = world.inode()?;
    let cancelling = json!({"edits": [
        {"old": "the loader\n", "new": "the cache\n"},
        {"old": "the cache\n", "new": "the loader\n"}
    ]});
    for (name, edits) in [
        ("same text", draft_edit("the loader\n", "the loader\n")),
        ("cancelling edits", cancelling.to_string()),
    ] {
        let output = world.patch(&edits)?;
        assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{name}");
        assert_eq!(fs::read_to_string(&world.draft)?, world.original, "{name}");
        assert_eq!(world.inode()?, inode, "{name}");
        assert_eq!(world.entries()?, before, "{name}");
    }

    let read_only = draft_edit("## Foreman", "## Goal\nFaster.\n\n## Foreman");
    let bare_architecture = json!({"edits": [
        {"old": "path: bug", "new": "path: architecture"},
        {"old": REASONED_CALLERS, "new": BARE_CALLERS},
        {"old": DRAFT_PLAN, "new": ARCHITECTURE_PLAN}
    ]});
    for (name, edits, finding) in [
        (
            "plan removed",
            draft_edit(DRAFT_PLAN, ""),
            "Evidence plan (bug)",
        ),
        ("read-only section", read_only, "Goal"),
        (
            "architecture with bare callers",
            bare_architecture.to_string(),
            "architecture needs Callers:",
        ),
        (
            "open question",
            draft_edit("## Foreman", "## Open questions\nWhich?\n\n## Foreman"),
            "open questions: ",
        ),
        (
            "undecided question",
            draft_edit(
                "## Foreman",
                "## Decisions\n### Decision needed, 2025-10-10\n\nWhich?\n\n## Foreman",
            ),
            "open questions: ",
        ),
    ] {
        let output = world.patch(&edits)?;
        assert_eq!(output.status.code(), Some(EXIT_FINDINGS), "{name}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        validate_command_result("refine", &result)?;
        assert_eq!(result["patched"], false, "{name}");
        assert_eq!(result["valid"], false, "{name}");
        assert_eq!(result["sha256"], world.digest, "{name}");
        let findings = result["findings"].to_string();
        assert!(findings.contains(finding), "{name}: {findings}");
        assert_eq!(fs::read_to_string(&world.draft)?, world.original, "{name}");
        assert_eq!(world.entries()?, before, "{name}");
    }

    let output = world.patch(&cache_edit())?;
    assert_eq!(output.status.code(), Some(EXIT_OK), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout)?;
    validate_command_result("refine", &result)?;
    let patched = fs::read_to_string(&world.draft)?;
    let expected = world
        .original
        .replace("the loader\n", "the loader and its cache\n");
    assert_eq!(patched, expected);
    assert_ne!(world.inode()?, inode);
    assert_eq!(result["patched"], true);
    assert_eq!(result["valid"], true);
    assert_eq!(result["sha256"], sha256_hex(patched.as_bytes()));
    assert_ne!(result["deferred_checks"], json!([]));
    let mode = fs::metadata(&world.draft)?.permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(world.entries()?, before);

    let replayed = world.patch(&cache_edit())?;
    assert_eq!(replayed.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert_eq!(fs::read_to_string(&world.draft)?, patched);
    Ok(())
}

#[test]
fn patch_draft_reports_a_receipt_that_it_cannot_write() -> TestResult {
    use std::os::fd::OwnedFd;
    let broken_pipe = || std::io::pipe().map(|(_, writer)| OwnedFd::from(writer));
    let unbound = || std::os::unix::net::UnixDatagram::unbound().map(OwnedFd::from);
    let invalid = draft_edit(DRAFT_PLAN, "");
    for (name, edits, stdout, changes) in [
        ("valid, broken pipe", cache_edit(), broken_pipe()?, true),
        ("valid, failed write", cache_edit(), unbound()?, true),
        (
            "invalid, broken pipe",
            invalid.clone(),
            broken_pipe()?,
            false,
        ),
        ("invalid, failed write", invalid, unbound()?, false),
    ] {
        let world = BoundDraft::new()?;
        let before = world.entries()?;
        let args = ["--expect-sha256", &world.digest];
        let output = world
            .command(world.bound(), &args, edits.as_bytes())?
            .stdout(stdout)
            .output()?;
        assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR), "{name}");
        let draft = fs::read_to_string(&world.draft)?;
        assert_eq!(draft != world.original, changes, "{name}");
        assert_eq!(draft.contains("and its cache"), changes, "{name}");
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            stderr.contains(&sha256_hex(draft.as_bytes())),
            "{name}: {stderr}"
        );
        assert_eq!(world.entries()?, before, "{name}");
    }
    Ok(())
}

#[test]
fn patch_draft_keeps_a_change_made_under_the_directory_lock() -> TestResult {
    use nix::fcntl::{Flock, FlockArg};
    let world = BoundDraft::new()?;
    let dir = fs::File::open(world.root.join("state"))?;
    let lock = Flock::lock(dir, FlockArg::LockExclusive).map_err(|(_, err)| err)?;
    let args = ["--expect-sha256", &world.digest];
    let mut child = world
        .command(world.bound(), &args, cache_edit().as_bytes())?
        .stderr(Stdio::null())
        .spawn()?;
    let changed = format!("{}\n", world.original);
    fs::write(&world.draft, &changed)?;
    drop(lock);
    assert_eq!(child.wait()?.code(), Some(EXIT_USAGE_OR_ERROR));
    assert_eq!(fs::read_to_string(&world.draft)?, changed);
    Ok(())
}

#[test]
fn refine_next_forwards_an_omitted_count_and_refuses_unfinished_writes() {
    let server = MockUnixRpcServer::start("refine-next.sock", |op, _| match op {
        "refine.next" => Ok(json!({
            "repo": "acme/app", "count": 2, "candidates": [], "next": [], "complete": false,
        })),
        _ => Err(RpcError::new("unknown_op", op)),
    });
    let wake = |tried: &str, written: &str, in_progress: &str| {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["refine", "acme/app", "--next", "--json"])
            .args(["--tried", tried, "--written", written])
            .args(["--in-progress", in_progress])
            .output()
            .unwrap();
        let sent = std::mem::take(&mut *server.captured.lock().unwrap());
        (output, sent)
    };

    let (output, sent) = wake("20", "20", "21");
    assert_eq!(output.status.code(), Some(EXIT_OK), "{output:?}");
    assert_eq!(sent.len(), 1);
    let params = &sent[0].1;
    assert_eq!(params["count"], Value::Null);
    assert_eq!(params["tried"], json!([20]));
    assert_eq!(params["written"], json!([20]));
    assert_eq!(params["in_progress"], json!([21]));

    for (tried, written, in_progress) in [("20", "22", "21"), ("20,21", "21", "21")] {
        let (output, sent) = wake(tried, written, in_progress);
        assert_eq!(
            output.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "{output:?}"
        );
        assert!(sent.is_empty(), "{sent:?}");
    }
}

#[test]
fn refine_apply_refuses_a_draft_from_another_attempt() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let draft = dir.path().join("1.md");
    let context_path = draft.with_extension("ctx.json");
    let mut valid = brief_context(&"a".repeat(40));
    let unbound = valid.to_string();
    let digest = sha256_hex(b"first attempt");
    valid["initial_draft_sha256"] = json!(digest);
    let context = valid.to_string();
    let with = |field: &str, value: Value| {
        let mut context = valid.clone();
        context[field] = value;
        context.to_string()
    };
    let corrupt = [
        "{".to_owned(),
        with("initial_draft_sha256", json!("bad")),
        with("initial_draft_sha256", json!(digest.to_uppercase())),
        context.replace(&format!("\"initial_draft_sha256\":\"{digest}\","), ""),
        context.replace("\"visual_qa\":null", "\"visual_qa\":{}"),
        with("issue", json!(0)),
        with("main", json!("abcdef1")),
        with("body", json!("Another body")),
    ];
    for text in &corrupt {
        assert_ne!(*text, context);
    }
    let non_utf8 = context.replace("Load.", "Lo?d.").into_bytes();
    let non_utf8 = non_utf8
        .into_iter()
        .map(|byte| if byte == b'?' { 0xff } else { byte });
    let mut corrupt: Vec<_> = corrupt.map(String::into_bytes).into();
    corrupt.push(non_utf8.collect());
    let server = MockUnixRpcServer::start("attempt.sock", |op, _| {
        Err(RpcError::new("refine.apply", op))
    });
    let apply = |target: &str, flag: &str, draft: &Path| {
        Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .arg("refine")
            .args(target.split(' '))
            .args([flag, "--verified-sha256", &digest])
            .args(["--expect-revision", &digest, "--apply"])
            .arg(draft)
            .output()
    };
    let reached_daemon = || !std::mem::take(&mut *server.captured.lock().unwrap()).is_empty();
    let rows = [
        ("", "first attempt", "acme/app 1", "refine.apply"),
        (&unbound, "first attempt", "acme/app 1", "refine.apply"),
        (&context, "first attempt", "acme/app 1", "draft-leftover"),
        (&context, "revised", "Acme/App 1", "refine.apply"),
        (&context, "revised", "acme/app 2", "draft-mismatch"),
        (&context, "revised", "acme/other 1", "draft-mismatch"),
    ]
    .map(|(context, text, target, rule)| (context.as_bytes(), text, target, Some(rule)));
    let corrupt = corrupt
        .iter()
        .map(|context| (context.as_slice(), "first attempt", "acme/app 1", None));
    for (context, text, target, rule) in rows.into_iter().chain(corrupt) {
        let refused = rule.is_some_and(|rule| rule.starts_with("draft-"));
        let exit = if refused {
            EXIT_FINDINGS
        } else {
            EXIT_USAGE_OR_ERROR
        };
        fs::write(&draft, text)?;
        if !context.is_empty() {
            fs::write(&context_path, context)?;
        }
        for flag in ["--dry-run", "--diff"] {
            let output = apply(target, flag, &draft)?;
            let case = format!("{target} {text} {flag}: {output:?}");
            assert_eq!(output.status.code(), Some(exit), "{case}");
            assert!(rule.is_none_or(|rule| case.contains(rule)), "{case}");
            assert_eq!(reached_daemon(), rule == Some("refine.apply"), "{case}");
            assert_eq!(fs::read_to_string(&draft)?, text, "{case}");
        }
    }

    let target = dir.path().join("target.json");
    fs::write(&target, &context)?;
    for linked in [target, dir.path().join("absent.json")] {
        fs::remove_file(&context_path)?;
        symlink(&linked, &context_path)?;
        let output = apply("acme/app 1", "--dry-run", &draft)?;
        assert_eq!(
            output.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "{linked:?}"
        );
        assert!(!reached_daemon(), "{linked:?}");
    }
    fs::remove_file(&context_path)?;
    fs::write(&context_path, &context)?;
    let alias = dir.path().join("alias.md");
    symlink(&draft, &alias)?;
    let output = apply("acme/app 1", "--dry-run", &alias)?;
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS));
    assert!(!reached_daemon());
    Ok(())
}

#[test]
fn refine_apply_human_diff_is_opt_in() -> Result<(), Box<dyn std::error::Error>> {
    assert_refine_apply_diff_is_opt_in(false)
}

#[test]
fn refine_apply_json_diff_is_opt_in() -> Result<(), Box<dyn std::error::Error>> {
    assert_refine_apply_diff_is_opt_in(true)
}

fn assert_refine_apply_diff_is_opt_in(json_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    let base = "a".repeat(40);
    let revision = "b".repeat(64);
    let refreshed_at = "2026-01-02T03:04:05Z";
    let finding = "Review the delivery boundary";
    let warning = "Follow-up may be needed";
    let notice = "Scope amendment recorded";
    let result = json!({
        "issue": 1,
        "action": "applied",
        "base": base,
        "refreshed_at": refreshed_at,
        "revision_before": "c".repeat(64),
        "revision_after": revision,
        "reasons": [],
        "cleared": [],
        "dropped": [],
        "labels": {"add": ["spec: ready"], "remove": ["spec: draft"]},
        "changes": [
            {"section": "Goal", "before": "Initial target\r\n\r\n", "after": "Updated target\n\nExtra detail\n"},
            {"section": "Out of scope", "before": "", "after": "Separate delivery\n"}
        ],
        "choices": {
            "kept": ["Keep the scope", "Keep the deadline"],
            "added": ["Validate with a fixture", "Publish the report", "Use the existing template"],
            "dropped": [{"text": "Send a notification", "reason": "The report covers the update"}]
        },
        "decisions": {"kept": 4, "added": 1},
        "findings": [finding],
        "warnings": [warning],
        "gaps": [],
        "founder_notices": [{"key": "scope", "message": notice}]
    });
    let rpc_result = result.clone();
    let server = MockUnixRpcServer::start("apply.sock", move |op, params| {
        if op != "refine.apply" {
            return Err(RpcError::new("unknown_op", op));
        }
        let mut response = rpc_result.clone();
        response["dry_run"] = params["dry_run"].clone();
        Ok(response)
    });
    let dir = TempDir::new()?;
    let draft_path = dir.path().join("draft.md");
    fs::write(&draft_path, "## Goal\nUpdated target\n")?;
    for (dry_run, diff) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("dry_run={dry_run}, diff={diff}");
        let mut command = Command::new(foreman_bin());
        command
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["refine", "acme/app", "1", "--apply"])
            .arg(&draft_path);
        if json_mode {
            command.arg("--json");
        }
        if dry_run {
            command.arg("--dry-run");
        } else {
            command.args(["--verified-sha256", &revision]);
            command.args(["--expect-revision", &revision]);
        }
        if diff {
            command.arg("--diff");
        }
        let output = command.output()?;
        assert_eq!(
            output.status.code(),
            Some(EXIT_OK),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if json_mode {
            let actual: Value = serde_json::from_slice(&output.stdout)?;
            let mut expected = result.clone();
            expected["dry_run"] = dry_run.into();
            if diff {
                expected.as_object_mut().unwrap().remove("decisions");
            } else {
                expected["changes"] = json!([
                    {"section": "Goal", "added_lines": 2, "removed_lines": 1},
                    {"section": "Out of scope", "added_lines": 1, "removed_lines": 0}
                ]);
                expected["choices"] = json!({"kept": 2, "added": 3, "dropped": 1});
            }
            assert_eq!(actual["changes"], expected["changes"], "{case}");
            assert_eq!(actual["choices"], expected["choices"], "{case}");
            assert_eq!(actual, expected, "{case}");
            validate_command_result("refine", &actual)?;
        } else {
            let stdout = std::str::from_utf8(&output.stdout)?;
            assert_eq!(
                stdout.contains("decisions: 4 kept, 1 new"),
                !diff,
                "{case}: {stdout}"
            );
            for body in [
                "Initial target",
                "Updated target",
                "Extra detail",
                "Separate delivery",
            ] {
                assert_eq!(stdout.contains(body), diff, "{case}: {stdout}");
            }
            for summary in ["Goal (+2, -1)", "Out of scope (+1, -0)"] {
                assert_eq!(
                    stdout.contains(summary),
                    dry_run && !diff,
                    "{case}: {stdout}"
                );
            }
            for metadata in [
                "#1: applied",
                &base,
                refreshed_at,
                &revision,
                "2 kept, 3 new, 1 removed",
                "1 added, 1 removed",
                finding,
                warning,
                notice,
            ] {
                assert!(stdout.contains(metadata), "{case}: {stdout}");
            }
        }
    }
    Ok(())
}

#[test]
fn bootstrap_startup_selects_the_digest_and_reports_errors_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let goal_file = dir.path().join("goal.json");
    let goal = json!({"version": 1, "select": {"under": 21}});
    fs::write(&goal_file, goal.to_string())?;
    let server = MockUnixRpcServer::start("bootstrap.sock", |op, params| {
        match (op, params["repo"].as_str()) {
            ("bootstrap", Some("acme/app")) => Ok(json!({"event_cursor": 7})),
            ("bootstrap.startup", Some("acme/app")) => {
                Ok(json!({"event_cursor": 8, "actions": [], "goal_received": params["goal"]}))
            }
            ("bootstrap.startup", Some("acme/unavailable")) => Err(RpcError::new(
                "internal",
                "authority.readiness: unavailable",
            )),
            _ => Err(RpcError::new("unknown_op", op)),
        }
    });
    for (repo, flags, expected) in [
        ("acme/app", vec![], Some(json!({"event_cursor": 7}))),
        (
            "acme/app",
            vec!["--startup", "--goal", goal_file.to_str().unwrap()],
            Some(json!({"event_cursor": 8, "actions": [], "goal_received": goal})),
        ),
        ("acme/unavailable", vec!["--startup"], None),
    ] {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["bootstrap", repo, "--json"])
            .args(&flags)
            .env_remove("HC_TERMINAL_ID")
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(expected) = expected {
            assert_eq!(output.status.code(), Some(EXIT_OK), "{flags:?}: {stderr}");
            assert_eq!(serde_json::from_slice::<Value>(&output.stdout)?, expected);
        } else {
            assert_eq!(output.status.code(), Some(EXIT_USAGE_OR_ERROR));
            let error: Value = serde_json::from_slice(&output.stdout)?;
            validate_command_error(&error)?;
            assert!(
                error["error"]
                    .as_str()
                    .unwrap()
                    .contains("authority.readiness")
            );
            assert!(stderr.contains("authority.readiness"), "{stderr}");
        }
    }
    Ok(())
}

const TARGET_ATTEMPT: &str = "00000000-0000-4000-8000-000000000001";

fn goal_echo_server() -> MockUnixRpcServer {
    MockUnixRpcServer::start("bare-target.sock", |op, params| match op {
        "repo.state" => {
            assert_eq!(params["repo"], "acme/app");
            Ok(json!({
                "repo": params["repo"],
                "today": "2027-01-15",
                "has_invalid": true,
                "rendered": "",
                "issues": [
                    {"number": 2128, "title": "Epic", "state": "container", "reasons": ["Epic"]},
                    {"number": 7, "title": "Task", "state": "refinable", "reasons": ["spec: draft"]},
                    {"number": 8, "title": "Broken", "state": "invalid", "reasons": ["type-missing"]},
                ],
            }))
        }
        "observability.lane_detail" if params["attempt_id"] == TARGET_ATTEMPT => Ok(json!({
            "lane": {
                "attempt_id": TARGET_ATTEMPT, "repo": "acme/app", "issue": 7, "attempt_num": 1,
                "state": "exited", "role": "implementer", "account": "primary", "started_at": 0,
            },
            "generations": [], "findings": [], "notices": [], "next_cursor": null,
        })),
        "observability.lane_detail" => Err(RpcError::new("not_found", "no such attempt")),
        "bootstrap" | "bootstrap.startup" => Ok(json!({"goal": params["goal"]})),
        _ => Err(RpcError::new("goal", params["goal"].to_string())),
    })
}

fn run_scoped(
    server: &MockUnixRpcServer,
    command: &[&str],
    flags: &[&str],
) -> std::io::Result<std::process::Output> {
    Command::new(foreman_bin())
        .arg("--socket")
        .arg(&server.socket_path)
        .args(command)
        .args(flags)
        .arg("--json")
        .env_remove("HC_TERMINAL_ID")
        .output()
}

#[test]
fn auto_resolved_issues_select_the_same_goal_as_their_explicit_flags()
-> Result<(), Box<dyn std::error::Error>> {
    let server = goal_echo_server();
    let run = |command: &[&str], flags: &[&str]| run_scoped(&server, command, flags);
    let bootstrap = &["bootstrap", "acme/app"][..];
    let startup = &["bootstrap", "acme/app", "--startup"][..];
    let handover = &["handover", "acme/app"][..];
    let recovery = &["recovery-prompt", "acme/app"][..];
    let plan = &["plan", "acme/app"][..];
    let equivalent = [
        (vec!["2128"], vec!["--under", "2128"]),
        (vec!["#2128"], vec!["--under", "2128"]),
        (vec!["7"], vec!["--issue", "7"]),
        (vec!["#7"], vec!["--issue", "7"]),
        (vec!["--target", "2128"], vec!["--under", "2128"]),
        (vec!["--target", "#7"], vec!["--issue", "7"]),
    ];
    for (command, takes_positional) in [
        (bootstrap, true),
        (startup, true),
        (handover, true),
        (recovery, true),
        (plan, false),
        (&["reconcile", "acme/app"], false),
        (&["refine", "acme/app", "--next"], false),
        (&["refine", "acme/app", "12"], false),
        (
            &["refine", "acme/app", "12", "--refresh", "--dry-run"],
            false,
        ),
        (&["launch", "acme/app", "12", "--dry-run"], false),
        (&["resume", "acme/app", "12", "--dry-run"], false),
        (
            &["resume", "--attempt-id", TARGET_ATTEMPT, "--dry-run"],
            false,
        ),
    ] {
        for (auto, explicit) in &equivalent {
            if auto[0] != "--target" && !takes_positional {
                continue;
            }
            let actual = run(command, auto)?;
            let expected = run(command, explicit)?;
            let mut value: Value = serde_json::from_slice(&actual.stdout)
                .map_err(|e| format!("{command:?} {auto:?}: {e}: {actual:?}"))?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{command:?} {auto:?}"
            );
            if command[0] == "bootstrap" {
                assert_eq!(
                    value.as_object_mut().unwrap().remove("resolved_targets"),
                    Some(json!([{
                        "number": explicit[1].parse::<u64>()?,
                        "selector": explicit[0].trim_start_matches("--"),
                    }])),
                    "{command:?} {auto:?}"
                );
            }
            assert_eq!(
                value,
                serde_json::from_slice::<Value>(&expected.stdout)?,
                "{command:?} {auto:?}"
            );
            assert!(
                value.to_string().contains(explicit[1]),
                "{command:?} {value}"
            );
        }
    }

    for command in [bootstrap, startup] {
        let combined = run(
            command,
            &[
                "--target", "2128", "--target", "7", "--target", "#7", "--label", "ui",
            ],
        )?;
        assert_eq!(
            serde_json::from_slice::<Value>(&combined.stdout)?,
            json!({
                "goal": {"version": 1, "select": {"all": [
                    {"any": [{"issue": 7}, {"under": 2128}]},
                    {"label": "ui"},
                ]}},
                "resolved_targets": [
                    {"number": 2128, "selector": "under"},
                    {"number": 7, "selector": "issue"},
                ],
            })
        );
    }

    let examples: Value = serde_json::from_str(include_str!(
        "../../../../contract/examples/output-formats.json"
    ))?;
    let mut digest = examples["commands"]["bootstrap-startup"].clone();
    digest["resolved_targets"] = json!([
        {"number": 2128, "selector": "under"},
        {"number": 7, "selector": "issue"},
    ]);
    validate_command_result("bootstrap-startup", &digest)?;
    for field in ["repo", "unknown"] {
        let mut extra = digest.clone();
        extra["authority"][field] = json!("acme/app");
        assert!(validate_command_result("bootstrap-startup", &extra).is_err());
    }
    Ok(())
}

#[test]
fn auto_resolving_targets_refuse_conflicting_and_unresolvable_issues()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let goal_file = dir.path().join("goal.json");
    fs::write(&goal_file, r#"{"version": 1, "select": {"under": 21}}"#)?;
    let goal_flags = ["--goal", goal_file.to_str().unwrap()];
    let server = goal_echo_server();
    let run = |command: &[&str], flags: &[&str]| run_scoped(&server, command, flags);
    let bootstrap = &["bootstrap", "acme/app"][..];
    let handover = &["handover", "acme/app"][..];
    let recovery = &["recovery-prompt", "acme/app"][..];
    let plan = &["plan", "acme/app"][..];
    let resume_missing = &[
        "resume",
        "--attempt-id",
        "00000000-0000-4000-8000-000000000002",
    ][..];
    let goal_alone = run(bootstrap, &goal_flags)?;
    assert_eq!(goal_alone.status.code(), Some(EXIT_OK));

    for (command, flags) in [
        (bootstrap, vec!["2128", "--under", "2128"]),
        (bootstrap, vec!["7", "--issue", "7"]),
        (bootstrap, vec!["7", goal_flags[0], goal_flags[1]]),
        (bootstrap, vec!["7", "--target", "2128"]),
        (handover, vec!["7", "--target", "2128"]),
        (recovery, vec!["7", "--target", "2128"]),
        (plan, vec!["--target", "7", "--issue", "7"]),
        (plan, vec!["--target", "7", "--under", "2128"]),
        (plan, vec!["--target", "7", goal_flags[0], goal_flags[1]]),
        (bootstrap, vec!["0"]),
        (bootstrap, vec!["#0"]),
        (bootstrap, vec!["#"]),
        (bootstrap, vec!["+7"]),
        (plan, vec!["--target", "0"]),
        (plan, vec!["--target", "+7"]),
    ] {
        let output = run(command, &flags)?;
        assert_eq!(
            output.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "{command:?} {flags:?}"
        );
        assert!(
            output.stdout.is_empty() && !output.stderr.is_empty(),
            "{command:?} {flags:?}"
        );
    }

    for (command, flags) in [
        (bootstrap, vec!["8"]),
        (bootstrap, vec!["404"]),
        (plan, vec!["--target", "7", "--target", "8"]),
        (&["launch", "acme/app", "12"], vec!["--target", "404"]),
        (&["resume", "acme/app", "12"], vec!["--target", "8"]),
        (
            &["refine", "acme/app", "12", "--refresh"],
            vec!["--target", "404"],
        ),
    ] {
        let output = run(command, &flags)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let number = flags.last().unwrap();
        assert_eq!(
            output.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "{command:?} {flags:?}"
        );
        assert!(output.stdout.is_empty(), "{command:?} {flags:?}");
        assert!(
            stderr.contains(&format!("--under {number}"))
                && stderr.contains(&format!("--issue {number}")),
            "{command:?} {flags:?}: {stderr}"
        );
    }

    let missing = run(resume_missing, &["--target", "7"])?;
    assert_eq!(missing.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no such attempt"));
    Ok(())
}

#[test]
fn online_plan_emits_excluded_labels_inside_plan_payload() -> Result<(), Box<dyn std::error::Error>>
{
    let server = MockUnixRpcServer::start("plan-exclude.sock", |op, params| {
        assert_eq!(op, "plan");
        assert_eq!(params["repo"], "acme/app");
        Ok(json!({
            "repo": "acme/app",
            "has_invalid": false,
            "pr_attention": [],
            "excluded_labels": ["perf-regression"],
            "plan": {
                "recovery": {
                    "stopped": false,
                    "stops": [],
                    "incidents": [],
                    "associated": true,
                    "eligible": [],
                    "excluded": [],
                },
                "repo": "acme/app",
                "today": "2027-01-15",
                "paused": false,
                "goal_pauses": [],
                "max_parallel": 2,
                "refine_ahead": 2,
                "running": [],
                "ready": [],
                "batch": [],
                "refinable": [],
                "refine_ahead_candidates": [],
                "refinement": { "count": 0, "candidates": [] },
                "paused_refinable": [],
                "human": [],
                "excluded_labels": ["perf-regression"],
            }
        }))
    });
    let output = Command::new(foreman_bin())
        .arg("--socket")
        .arg(&server.socket_path)
        .args(["plan", "acme/app", "--json"])
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(EXIT_OK),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let emitted: Value = serde_json::from_slice(&output.stdout)?;
    validate_command_result("plan", &emitted)?;
    assert_eq!(emitted["excluded_labels"], json!(["perf-regression"]));
    Ok(())
}

#[test]
fn reconcile_prints_info_and_health_without_reporting_findings()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockUnixRpcServer::start("reconcile.sock", |op, params| {
        if op != "reconcile" {
            return Err(RpcError::new("unknown_op", op));
        }
        let mut actions =
            vec![json!({"action": "review_notice", "kind": "info", "notice_id": "notice-1"})];
        match params["repo"].as_str() {
            Some("acme/warning") => actions.push(
                json!({"action": "review_notice", "kind": "warning", "notice_id": "notice-2"}),
            ),
            Some("acme/health") => actions
                .push(json!({"action": "review_notice", "kind": "health", "notice_id": "n-3"})),
            Some("acme/stalled") => {
                actions.push(json!({"action": "inspect_stalled_lane", "issue": 2}))
            }
            _ => {}
        }
        Ok(json!({"repo": params["repo"], "actions": actions}))
    });
    for (repo, count, exit) in [
        ("acme/info", 1, EXIT_OK),
        ("acme/health", 2, EXIT_OK),
        ("acme/warning", 2, EXIT_FINDINGS),
        ("acme/stalled", 2, EXIT_FINDINGS),
    ] {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["reconcile", repo, "--json"])
            .output()?;
        assert_eq!(output.status.code(), Some(exit), "{repo}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(result["actions"].as_array().map(Vec::len), Some(count));
        assert_eq!(result["actions"][0]["notice_id"], "notice-1");
    }
    Ok(())
}

#[test]
fn events_stream_handles_stdout_broken_pipe_cleanly_without_panic() {
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("pipe.sock");
    let sock_srv = sock.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let srv = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = UnixListener::bind(&sock_srv).unwrap();
            let _ = ready_tx.send(());
            let (mut stream, _) = tokio::select! {
                _ = &mut stop_rx => return,
                res = listener.accept() => res.unwrap(),
            };
            let req = FrameReader::new()
                .read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
            for seq in 1u64.. {
                let ev = json!({ "seq": seq, "repo": "acme/app", "event": { "type": "notice_emitted" } });
                let chunk = RpcResponse::stream_chunk(req.id, ev);
                let res = tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    res = write_json_frame(&mut stream, &chunk, MAX_CONTROL_FRAME_BYTES) => res,
                };
                if res.is_err() {
                    break;
                }
            }
        });
    });

    ready_rx.blocking_recv().unwrap();
    // Single-threaded `/bin/sh` pipeline prevents sibling test threads inheriting the pipe read FD.
    let (stderr_file, status_file) = (dir.path().join("events.err"), dir.path().join("events.rc"));
    let pipeline = r#"("$1" --socket "$2" events --json 2>"$3"; printf '%s\n' "$?" > "$4") | { IFS= read -r line; printf '%s\n' "$line"; }"#;
    let out = Command::new("/bin/sh")
        .args(["-c", pipeline, "sh"])
        .args([
            foreman_bin(),
            sock,
            stderr_file.clone(),
            status_file.clone(),
        ])
        .output()
        .unwrap();
    let _ = stop_tx.send(());
    srv.join().unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["seq"],
        1
    );
    let rc: i32 = fs::read_to_string(&status_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let err = fs::read_to_string(&stderr_file).unwrap();
    assert_eq!((rc, err.as_str()), (EXIT_OK, ""));
}

#[test]
fn cli_usage_validation_rejects_invalid_inputs_and_never_echoes_env_values() {
    let invalid_invocations: &[&[&str]] = &[
        &["events", "--batch-ms", "30001"],
        &["events", "--batch-ms", "-1"],
        &["events", "--max-wait-secs", "0"],
        &["events", "--max-wait-secs", "3601"],
        &["--socket", "", "ping", "--json"],
        &["--socket", "   ", "ping", "--json"],
        &["--timeout-ms", "0", "ping", "--json"],
        &["--timeout-ms", "3600001", "ping", "--json"],
        &[
            "stop",
            "--attempt-id",
            "00000000-0000-4000-8000-000000000001",
            "acme/app",
            "11",
            "--json",
        ],
        &["stop", "acme/app", "--json"],
        &["stop", "--json"],
        &["stop", "acme/app", "0", "--json"],
        &["stop", "--attempt-id", "   ", "--json"],
        &["stop", "acme/app", "11", "--grace-ms", "3600001", "--json"],
        &["stop", "acme/app", "11", "--kill", "--term", "--json"],
        &[
            "resume",
            "--attempt-id",
            "00000000-0000-4000-8000-000000000001",
            "acme/app",
            "11",
            "--json",
        ],
        &["resume", "--json"],
        &["resume", "acme/app", "11", "--reason", "bogus", "--json"],
        &[
            "park-armed",
            "--attempt-id",
            "00000000-0000-4000-8000-000000000001",
            "acme/app",
            "11",
            "--pr",
            "5",
            "--json",
        ],
        &["park-armed", "acme/app", "11", "--pr", "0", "--json"],
        &["plan", "--fixture", "/tmp/f.yml", "acme/app", "--json"],
        &["plan", "acme/app", "--running", "1", "--json"],
        &["plan", "acme/app", "--config", "/tmp/c.yml", "--json"],
        &["launch", "acme/app", "0", "--json"],
        &["plan", "acme/app", "--priority", "p9", "--json"],
        &["launch", "acme/app", "1", "--issue", "0", "--json"],
        &[
            "reconcile",
            "acme/app",
            "--goal",
            "/nonexistent/goal.json",
            "--json",
        ],
        &[
            "bootstrap",
            "acme/app",
            "--goal",
            "/nonexistent/goal.json",
            "--issue",
            "1",
            "--json",
        ],
        &["launch", "acme/app", "1", "--account", "bogus", "--json"],
        &["notify", "acme/app", "--ack", "notice-1", "--json"],
        &["notify", "--ack", "  ", "--json"],
        &["notify", "--ack", "wake-1", "--kind", "info", "--json"],
        &[
            "notify",
            "acme/app",
            "--kind",
            "info",
            "--message",
            "   ",
            "--json",
        ],
        &[
            "notify",
            "acme/app",
            "--kind",
            "info",
            "--message",
            "ok",
            "--issue",
            "0",
            "--json",
        ],
        &[
            "notify",
            "acme/app",
            "--kind",
            "info",
            "--message",
            "ok",
            "--pr",
            "0",
            "--json",
        ],
    ];

    for args in invalid_invocations {
        let out = Command::new(foreman_bin()).args(*args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "args={args:?}"
        );
        assert!(out.stdout.is_empty(), "args={args:?}");
        assert!(!out.stderr.is_empty(), "args={args:?}");
    }

    let secret_marker = "SECRET_ENV_VALUE_NEVER_ECHO";
    for bad_env in [
        secret_marker.to_owned(),
        format!("={secret_marker}"),
        format!("BAD KEY={secret_marker}"),
    ] {
        let out = Command::new(foreman_bin())
            .args(["launch", "acme/app", "1", "--env", &bad_env, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR));
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.is_empty());
        assert!(!stderr.contains(secret_marker));
    }
}

#[test]
fn activity_slo_sends_an_absolute_log_and_never_shows_an_unknown_ratio_as_zero() {
    let server = MockUnixRpcServer::start("activity.sock", |op, params| {
        assert_eq!(op, "activity.report");
        let counts = json!({
            "total": 0, "starting": 0, "running": 0, "parked_armed": 0, "resuming": 0,
            "exited": 0, "merged": 0, "retired": 0,
        });
        let mut report = json!({
            "since": "a", "until": "b", "limit": 200, "truncated": false, "total_lanes": counts,
            "total_events": 0, "repos": [], "events": [],
        });
        if params["slo"] == true {
            let log = Path::new(params["admission_log"].as_str().unwrap());
            assert!(log.is_absolute());
            report["slo"] = json!({
                "admission_log": "unreadable", "admission_records": 0, "malformed_records": 0,
                "zero_active_eligible_minutes": 0.0, "all_in_session_eligible_minutes": 0.0,
                "zero_active_eligible_ratio": null, "unknown_minutes": 60.0,
                "barrier_delay_minutes": 0.0, "barrier_delay_events": 0,
                "refinements": {
                    "attempts": 0, "dry_runs": 0, "outcomes": {}, "failure_codes": {},
                    "preview": null, "apply": null, "total": null,
                },
            });
            if log.ends_with("read.log") {
                report["slo"]["admission_log"] = json!("read");
                report["slo"]["ready_unlaunched_minutes"] = json!(7.5);
                report["slo"]["awaiting_refinement_minutes"] = json!(2.5);
            }
        } else {
            assert_eq!(params, &json!({}));
        }
        Ok(report)
    });
    let run = |args: &[&str]| {
        let output = Command::new(foreman_bin())
            .arg("--socket")
            .arg(&server.socket_path)
            .arg("activity")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), text)
    };
    let (status, text) = run(&["--slo", "--admission-log", "relative.log"]);
    assert_eq!(status, Some(EXIT_OK));
    assert!(text.contains("unknown") && !text.contains('%'), "{text}");
    let read_log = ["--slo", "--admission-log", "read.log"];
    let (status, split) = run(&read_log);
    assert_eq!(status, Some(EXIT_OK));
    assert!(split.contains("7.5") && split.contains("2.5"), "{split}");
    assert_eq!(split.lines().count(), text.lines().count() + 1, "{split}");
    let (_, split) = run(&[&read_log[..], &["--json"]].concat());
    let split: Value = serde_json::from_str(&split).unwrap();
    assert_eq!(split["slo"]["ready_unlaunched_minutes"], 7.5);
    assert_eq!(split["slo"]["awaiting_refinement_minutes"], 2.5);
    let (_, json) = run(&["--slo", "--json"]);
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["slo"]["zero_active_eligible_ratio"], Value::Null);
    assert_eq!(json["slo"].get("ready_unlaunched_minutes"), None);
    assert_eq!(json["slo"].get("awaiting_refinement_minutes"), None);
    let (_, plain) = run(&["--json"]);
    let plain: Value = serde_json::from_str(&plain).unwrap();
    assert_eq!(plain.get("slo"), None);
    let (status, _) = run(&["--admission-log", "x"]);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR));
}
