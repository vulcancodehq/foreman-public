use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_contract::schema::{validate_command_error, validate_command_result};
use foreman_protocol::observability::LANE_LOG_DIR;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, RpcError};
use foreman_test_support::{ChildGuard, FifoRendezvous, MockUnixRpcServer};
use foremand::test_support::{InProcessForemand, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{assert_schema_rejects, foreman_cmd, run_cli};

fn run_cli_json(sock: &Path, args: &[&str]) -> (i32, Value) {
    let (code, stdout, stderr) = run_cli(Some(sock), args);
    let val: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for args={args:?} (exit={code}): {e}\nstdout={stdout}\nstderr={stderr}"
        )
    });
    (code, val)
}

fn assert_outside_goal(sock: &Path, args: &[&str], reason: &str) {
    let (code, stdout, stderr) = run_cli(Some(sock), args);
    assert_eq!(code, EXIT_FINDINGS, "args={args:?}");
    assert!(stdout.is_empty(), "args={args:?}");
    assert!(stderr.contains(reason), "args={args:?}");
}

fn run_cli_human(sock: &Path, args: &[&str]) -> (i32, String) {
    let (code, stdout, _) = run_cli(Some(sock), args);
    (code, stdout)
}

#[test]
fn founder_notice_ack_supports_preview_json_and_human_output() {
    let daemon = InProcessForemand::start();
    let sock = &daemon.socket_path;
    assert_eq!(
        run_cli_json(sock, &["register", "acme/app", "--json"]).0,
        EXIT_OK
    );
    let (code, record) = run_cli_json(
        sock,
        &[
            "founder-notice",
            "acme/app",
            "--cause",
            "main-ci-advisory",
            "--message",
            "Check CI",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    validate_command_result("founder-notice", &record).unwrap();
    let id = record["notice"]["notice_id"].as_str().unwrap();
    let (code, list) = run_cli_json(sock, &["founder-notice", "--list", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(list["notices"][0]["notice_id"], id);
    validate_command_result("founder-notice", &list).unwrap();
    for args in [
        &["--ack", "   "][..],
        &["--ack", id, "--list"],
        &["--ack", id, "--all"],
        &["--ack", id, "--message", "text"],
        &["acme/app", "--ack", id],
    ] {
        let out = foreman_cmd()
            .arg("--socket")
            .arg(sock)
            .args(["founder-notice", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR), "{args:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{args:?}");
    }
    let (code, preview) = run_cli_json(
        sock,
        &["founder-notice", "--ack", id, "--dry-run", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        preview,
        json!({"notice_id": id, "dry_run": true, "acknowledged": true})
    );
    validate_command_result("founder-notice", &preview).unwrap();
    let (code, human) = run_cli_human(sock, &["founder-notice", "--ack", id]);
    assert_eq!(code, EXIT_OK);
    assert!(human.contains(id));
    let (code, repeat) = run_cli_json(sock, &["founder-notice", "--ack", id, "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        repeat,
        json!({"notice_id": id, "dry_run": false, "acknowledged": false})
    );
    validate_command_result("founder-notice", &repeat).unwrap();
}

#[test]
fn in_process_foremand_end_to_end_exercises_every_cli_rpc_op_json_and_smoke_human() {
    let mut daemon =
        InProcessForemand::start_with_tracker_write(MockTrackerClient::with_armed_pulls());
    let sock = daemon.socket_path.clone();

    let (code, ping_val) = run_cli_json(&sock, &["ping", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert!(ping_val["pid"].as_u64().unwrap() > 0);

    let cfg_dir = TempDir::new().unwrap();
    let foreman_yml = cfg_dir.path().join("foreman.yml");
    fs::write(
        &foreman_yml,
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 3\n",
    )
    .unwrap();
    let base_sha = "a".repeat(40);
    let (code, reg_val) = run_cli_json(
        &sock,
        &[
            "register",
            "acme/app",
            "--default-branch",
            "develop",
            "--default-sha",
            &base_sha,
            "--config",
            foreman_yml.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(reg_val["repo"]["default_branch"], "develop");

    let (code, rereg_val) = run_cli_json(&sock, &["register", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(rereg_val["repo"]["default_branch"], "develop");
    assert_eq!(rereg_val["repo"]["default_sha"], base_sha);

    let (code, clean_rec) = run_cli_json(&sock, &["reconcile", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(clean_rec["actions"], json!([]));

    for issue_num in [11, 12, 13] {
        daemon.seed_ready_issue("acme/app", issue_num);
    }

    let (code, boot_val) = run_cli_json(&sock, &["bootstrap", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(boot_val["repo"]["repo"], "acme/app");
    assert_eq!(boot_val["broker"]["available"], true);

    let (code, status_val) = run_cli_json(&sock, &["status", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(status_val["repos"].as_array().unwrap().len(), 1);
    let (code, status_human) = run_cli_human(&sock, &["status"]);
    assert_eq!(code, EXIT_OK);
    assert!(!status_human.trim().is_empty());

    let (code, plan_val) = run_cli_json(&sock, &["plan", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    validate_command_result("plan", &plan_val).unwrap();
    let ready_nums: Vec<u64> = plan_val["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["number"].as_u64().unwrap())
        .collect();
    assert_eq!(ready_nums, vec![11, 12, 13]);

    daemon
        .daemon()
        .core()
        .set_relation_completeness("acme/app", foremand::RelationCompleteness::complete());
    let goal_dir = TempDir::new().unwrap();
    let goal_file = goal_dir.path().join("goal.json");
    fs::write(
        &goal_file,
        r#"{"version":1,"select":{"any":[{"issue":11},{"issue":13}]}}"#,
    )
    .unwrap();
    let goal_path = goal_file.to_str().unwrap();
    for (args, targets) in [
        (
            vec!["plan", "acme/app", "--issue", "12", "--json"],
            json!([12]),
        ),
        (
            vec![
                "plan", "acme/app", "--issue", "11", "--issue", "13", "--json",
            ],
            json!([11, 13]),
        ),
        (
            vec!["plan", "acme/app", "--goal", goal_path, "--json"],
            json!([11, 13]),
        ),
    ] {
        let (code, val) = run_cli_json(&sock, &args);
        assert_eq!(code, EXIT_OK, "args={args:?} val={val}");
        validate_command_result("plan", &val).unwrap();
        assert_eq!(val["scope"]["targets"], targets, "args={args:?}");
    }
    let (code, scoped_boot) =
        run_cli_json(&sock, &["bootstrap", "acme/app", "--issue", "12", "--json"]);
    assert_eq!(
        (code, &scoped_boot["plan"]["scope"]["targets"]),
        (EXIT_OK, &json!([12]))
    );
    assert_outside_goal(
        &sock,
        &[
            "launch",
            "acme/app",
            "11",
            "--issue",
            "12",
            "--dry-run",
            "--json",
        ],
        "#11 is outside the goal",
    );
    for (args, expected) in [
        (
            vec![
                "launch",
                "acme/app",
                "12",
                "--issue",
                "12",
                "--dry-run",
                "--json",
            ],
            EXIT_OK,
        ),
        (
            vec![
                "launch",
                "acme/app",
                "12",
                "--issue",
                "99",
                "--dry-run",
                "--json",
            ],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            vec!["plan", "acme/app", "--milestone", "Nope", "--json"],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            vec!["reconcile", "acme/app", "--label", "nope", "--json"],
            EXIT_USAGE_OR_ERROR,
        ),
    ] {
        let (code, val) = run_cli_json(&sock, &args);
        assert_eq!(code, expected, "args={args:?} val={val}");
        if expected == EXIT_USAGE_OR_ERROR {
            validate_command_error(&val).unwrap();
        }
    }

    let (code, dry_launch) = run_cli_human(&sock, &["launch", "acme/app", "11", "12", "--dry-run"]);
    assert_eq!(code, EXIT_OK);
    assert!(dry_launch.contains("acme/app") && dry_launch.contains("#11"));

    let (code, launch_val) = run_cli_json(
        &sock,
        &[
            "launch",
            "acme/app",
            "11",
            "12",
            "13",
            "--route",
            "e2e",
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            "exec sleep 60",
            "--env",
            "CLI_E2E=1",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    validate_command_result("v2-launch", &launch_val).unwrap();
    let mut invalid_launch = launch_val.clone();
    invalid_launch["launched"][0]["capability_id"] = json!(false);
    assert!(validate_command_result("v2-launch", &invalid_launch).is_err());
    let launched = launch_val["launched"].as_array().unwrap();
    assert_eq!(launched.len(), 3);
    assert!(
        launched
            .iter()
            .all(|l| l["state"] == "running" && l["pid"].as_u64().is_some())
    );
    let attempt_11 = launched.iter().find(|l| l["issue"] == 11).unwrap()["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    for (command, definition) in [("bootstrap", "bootstrap"), ("status", "v2-status")] {
        let (code, result) = run_cli_json(&sock, &[command, "acme/app", "--json"]);
        assert_eq!(code, EXIT_OK);
        let lanes = result["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 3);
        for lane in lanes {
            assert!(lane["skill"].is_string());
            assert_eq!(lane.get("retirement"), Some(&Value::Null));
            assert_eq!(lane["spawn_attempted"], true);
        }
        validate_command_result(definition, &result).unwrap();
    }
    let (code, lanes) = run_cli_json(&sock, &["lanes", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(lanes["lanes"].as_array().unwrap().len(), 3);
    for definition in ["v2-lanes", "lanes"] {
        validate_command_result(definition, &lanes).unwrap();
    }

    let (code, park_val) = run_cli_json(
        &sock,
        &["park-armed", "acme/app", "11", "--pr", "101", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(park_val["state"], "parked_armed");
    assert_eq!(park_val["capability_revoked"], true);

    assert_outside_goal(
        &sock,
        &[
            "resume",
            "--attempt-id",
            &attempt_11,
            "--issue",
            "12",
            "--dry-run",
            "--json",
        ],
        "#11 is outside the goal",
    );
    let (code, dry_resume) = run_cli_json(
        &sock,
        &[
            "resume",
            "--attempt-id",
            &attempt_11,
            "--reason",
            "conflict",
            "--issue",
            "11",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(
        (code, dry_resume["dry_run"].as_bool()),
        (EXIT_OK, Some(true))
    );
    validate_command_result("resume", &dry_resume).unwrap();
    let (_, st_after_dry_resume) = run_cli_json(&sock, &["status", "acme/app", "--json"]);
    assert_eq!(
        st_after_dry_resume["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["attempt_id"] == attempt_11)
            .unwrap()["state"],
        "parked_armed"
    );

    let (code, resume_val) = run_cli_json(
        &sock,
        &[
            "resume",
            "--attempt-id",
            &attempt_11,
            "--reason",
            "conflict",
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            "exec sleep 60",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(resume_val["previous_state"], "parked_armed");
    assert_eq!(resume_val["new_state"], "running");
    validate_command_result("resume", &resume_val).unwrap();

    let (code, dry_stop) = run_cli_json(
        &sock,
        &["stop", "--attempt-id", &attempt_11, "--dry-run", "--json"],
    );
    assert_eq!((code, dry_stop["dry_run"].as_bool()), (EXIT_OK, Some(true)));
    validate_command_result("stop", &dry_stop).unwrap();
    assert_schema_rejects(
        "stop",
        &dry_stop,
        &[
            "/attempt_id",
            "/repo",
            "/issue",
            "/dry_run",
            "/previous_state",
            "/new_state",
            "/capability_revoked",
            "/exit",
        ],
        &[
            ("/new_state", json!("stopped")),
            ("/exit", json!({ "outcome": "exited" })),
        ],
    );
    let (_, st_after_dry_stop) = run_cli_json(&sock, &["status", "acme/app", "--json"]);
    assert_eq!(
        st_after_dry_stop["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["attempt_id"] == attempt_11)
            .unwrap()["state"],
        "running"
    );

    for (args, exp_state) in [
        (
            vec!["stop", "--attempt-id", &attempt_11, "--kill", "--json"],
            "exited",
        ),
        (vec!["stop", "acme/app", "12", "--term", "--json"], "exited"),
        (
            vec!["stop", "acme/app", "13", "--grace-ms", "2000", "--json"],
            "exited",
        ),
    ] {
        let (code, stop_val) = run_cli_json(&sock, &args);
        assert_eq!(code, EXIT_OK);
        assert_eq!(stop_val["new_state"], exp_state);
        assert_eq!(stop_val["capability_revoked"], true);
        validate_command_result("stop", &stop_val)
            .unwrap_or_else(|error| panic!("{args:?} emitted {stop_val}: {error}"));
    }

    let (code, dry_notify) = run_cli_json(
        &sock,
        &[
            "notify",
            "acme/app",
            "--kind",
            "warning",
            "--message",
            "dry notice",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(
        (code, dry_notify["dry_run"].as_bool()),
        (EXIT_OK, Some(true))
    );
    validate_command_result("notify", &dry_notify).unwrap();
    let (code, rec_after_dry_notify) = run_cli_json(&sock, &["reconcile", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert!(
        !rec_after_dry_notify["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "review_notice")
    );

    let (code, notify_val) = run_cli_json(
        &sock,
        &[
            "notify",
            "acme/app",
            "--kind",
            "warning",
            "--message",
            "cli e2e notice",
            "--issue",
            "11",
            "--pr",
            "101",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(notify_val["notice"]["pr"], 101);
    validate_command_result("notify", &notify_val).unwrap();
    assert_schema_rejects(
        "notify",
        &notify_val,
        &[
            "/dry_run",
            "/notice",
            "/notice/notice_id",
            "/notice/repo",
            "/notice/kind",
            "/notice/message",
            "/notice/issue",
            "/notice/pr",
            "/notice/acknowledged",
            "/notice/created_at",
            "/notice/updated_at",
        ],
        &[
            ("/notice/kind", json!("action-required")),
            ("/notice", json!(1)),
        ],
    );

    let (code, reconcile_val) = run_cli_json(&sock, &["reconcile", "acme/app", "--json"]);
    assert_eq!(code, EXIT_FINDINGS);
    assert!(
        reconcile_val["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "review_notice")
    );

    let (code, dry_verify) = run_cli_json(&sock, &["verify", "acme/app", "--dry-run", "--json"]);
    assert_eq!(
        (code, dry_verify["dry_run"].as_bool()),
        (EXIT_OK, Some(true))
    );
    assert_eq!(dry_verify["verified"], json!([]));
    validate_command_result("verify", &dry_verify).unwrap();

    let (code, verify_val) = run_cli_json(&sock, &["verify", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(verify_val["verified"], json!([]));
    validate_command_result("verify", &verify_val).unwrap();

    let out = foreman_cmd()
        .arg("--socket")
        .arg(&sock)
        .args([
            "events", "acme/app", "--since", "0", "--limit", "3", "--json",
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
    assert_eq!(lines.len(), 3);
    for line in lines {
        let ev: Value = serde_json::from_str(line).unwrap();
        assert_eq!(ev["repo"], "acme/app");
        assert!(ev["seq"].as_i64().unwrap() > 0);
    }

    daemon.send_signed_issue_webhook(
        "acme/app",
        json!({
            "number": 99,
            "state": "open",
            "title": "Malformed issue",
            "body": "Missing required sections",
            "labels": [{ "name": "spec: ready" }],
        }),
    );
    let (code, invalid_plan) = run_cli_json(&sock, &["plan", "acme/app", "--json"]);
    assert_eq!(code, EXIT_FINDINGS);
    validate_command_result("plan", &invalid_plan).unwrap();

    daemon.shutdown();
}

#[test]
fn logs_show_what_foremand_recorded_and_follow_a_lane_to_its_end() {
    let daemon = InProcessForemand::start();
    let sock = daemon.socket_path.clone();
    let base_sha = "a".repeat(40);
    let cfg_dir = TempDir::new().unwrap();
    let config = cfg_dir.path().join("foreman.yml");
    fs::write(
        &config,
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n",
    )
    .unwrap();
    let register = [
        "register",
        "acme/app",
        "--default-sha",
        &base_sha,
        "--config",
        config.to_str().unwrap(),
        "--json",
    ];
    assert_eq!(run_cli_json(&sock, &register).0, EXIT_OK);
    daemon.seed_ready_issue("acme/app", 11);
    let mut gate = FifoRendezvous::open(cfg_dir.path().join("gate.fifo")).unwrap();
    let script = format!(
        "echo cap=$FOREMAN_LANE_CAP; read _ < '{}'; echo done",
        gate.path().display()
    );
    let launch = [
        "launch",
        "acme/app",
        "11",
        "--command",
        "/bin/sh",
        "--arg",
        "-c",
        "--arg",
        &script,
        "--json",
    ];
    let (code, launched) = run_cli_json(&sock, &launch);
    assert_eq!(code, EXIT_OK, "{launched}");
    let id = launched["launched"][0]["attempt_id"].as_str().unwrap();

    let logs_dir = &daemon.daemon().core().config.lane_logs_dir;
    let home = logs_dir
        .to_str()
        .and_then(|dir| dir.strip_suffix(LANE_LOG_DIR))
        .map(|home| Path::new(home).canonicalize().unwrap())
        .unwrap();
    let logs = |args: &[&str]| {
        let mut command = foreman_cmd();
        command
            .env("HOME", &home)
            .current_dir(&home)
            .arg("--socket")
            .arg(&sock)
            .args(["logs", "lane"])
            .args(args);
        command
    };
    let mut follow = ChildGuard::new(
        logs(&["issue:11", "--follow"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(follow.as_mut().unwrap().stdout.take().unwrap()).lines();
    let shown = lines.find(|line| line.as_ref().unwrap().contains(" stdout "));
    assert!(shown.unwrap().unwrap().ends_with("stdout cap=[REDACTED]"));
    gate.signal().unwrap();
    let rest: Vec<_> = lines.map(Result::unwrap).collect();
    assert!(rest[0].ends_with("stdout done"), "{rest:?}");
    assert!(rest[1].contains("meta generation_end"), "{rest:?}");
    assert_eq!(follow.wait().unwrap().code(), Some(EXIT_OK));

    let output = logs(&[id, "--json"]).output().unwrap();
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["attempt_id"], id);
    assert_eq!(document["generation"], 1);
    assert_eq!(document["records"].as_array().unwrap().len(), 4);
}

#[test]
fn exec_slot_build_over_founder_and_lane_sockets_and_fail_closed_uid() {
    use foreman_protocol::{FOREMAN_DAEMON_UID_ENV, FOREMAN_LANE_CAP_ENV, SlotKind};

    let mut daemon = InProcessForemand::start();
    let sock = daemon.socket_path.clone();
    let lane_sock = daemon.lane_socket_path.clone();

    let out = foreman_cmd()
        .arg("--socket")
        .arg(&sock)
        .args([
            "exec",
            "--slot",
            "build",
            "--lease-ttl-secs",
            "30",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "printf 'slot=%s' \"$FOREMAN_SLOT_INDEX\"",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let exec_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(exec_json["exit_code"], 0);
    assert_eq!(exec_json["stdout"], "slot=0");
    assert_eq!(exec_json["lease"]["kind"], "build");
    assert_eq!(exec_json["lease"]["slot_index"], 0);

    let after_founder = daemon
        .block_on(daemon.daemon().core().governor.slot_status(SlotKind::Build))
        .unwrap();
    assert_eq!(after_founder.active_count, 0);

    let out = foreman_cmd()
        .arg("--socket")
        .arg(&sock)
        .args(["exec", "--slot", "build", "--", "/bin/sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    let after_nonzero = daemon
        .block_on(daemon.daemon().core().governor.slot_status(SlotKind::Build))
        .unwrap();
    assert_eq!(after_nonzero.active_count, 0);

    let cap_dir = TempDir::new().unwrap();
    let foreman_yml = cap_dir.path().join("foreman.yml");
    fs::write(
        &foreman_yml,
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 3\n",
    )
    .unwrap();
    let mut cap_fifo = FifoRendezvous::open(cap_dir.path().join("lane.cap.fifo")).unwrap();
    let (code, _) = run_cli_json(
        &sock,
        &[
            "register",
            "acme/app",
            "--default-branch",
            "main",
            "--default-sha",
            &"a".repeat(40),
            "--config",
            foreman_yml.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    daemon.seed_ready_issue("acme/app", 5);
    let launch_cmd = format!(
        "printf '%s\\n' \"$FOREMAN_LANE_CAP\" > '{}' && exec sleep 60",
        cap_fifo.path().display()
    );
    let (code, launched) = run_cli_json(
        &sock,
        &[
            "launch",
            "acme/app",
            "5",
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            &launch_cmd,
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    let attempt_id = launched["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let lane_cap = cap_fifo.read_line(Duration::from_secs(5)).unwrap();
    assert!(
        !lane_cap.is_empty(),
        "lane must write minted FOREMAN_LANE_CAP"
    );

    let fail_closed = foreman_cmd()
        .env(FOREMAN_LANE_CAP_ENV, &lane_cap)
        .env_remove(FOREMAN_DAEMON_UID_ENV)
        .env("FOREMAN_SOCKET", &lane_sock)
        .args(["exec", "--slot", "build", "--", "/bin/true"])
        .output()
        .unwrap();
    assert_eq!(fail_closed.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let euid = foreman_ipc::current_euid().to_string();
    let lane_exec = foreman_cmd()
        .env(FOREMAN_LANE_CAP_ENV, &lane_cap)
        .env(FOREMAN_DAEMON_UID_ENV, &euid)
        .env("FOREMAN_SOCKET", &lane_sock)
        .args([
            "exec",
            "--slot",
            "build",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "printf lane-ok",
        ])
        .output()
        .unwrap();
    assert_eq!(
        lane_exec.status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&lane_exec.stderr)
    );
    let lane_json: Value = serde_json::from_slice(&lane_exec.stdout).unwrap();
    assert_eq!(lane_json["exit_code"], 0);
    assert_eq!(lane_json["stdout"], "lane-ok");
    assert_eq!(lane_json["lease"]["holder_id"], attempt_id);
    assert_eq!(lane_json["lease"]["repo"], "acme/app");

    let (code, status_json) = run_cli_json(&sock, &["status", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(status_json["governor"]["active_lanes"], 1);
    assert_eq!(status_json["governor"]["active_coding_lanes"], 1);
    assert_eq!(status_json["governor"]["build_slots"]["active_count"], 0);

    let status_human = foreman_cmd()
        .arg("--socket")
        .arg(&sock)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(status_human.status.code(), Some(EXIT_OK));
    let human_text = String::from_utf8(status_human.stdout).unwrap();
    assert!(human_text.contains("pressure="));
    assert!(human_text.contains("coding=1/"));
    assert!(human_text.contains("builds=0/"));

    let bad_wait = foreman_cmd()
        .arg("--socket")
        .arg(&sock)
        .args([
            "exec",
            "--slot",
            "build",
            "--wait-timeout-ms",
            "999999999999",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_wait.status.code(), Some(EXIT_USAGE_OR_ERROR));

    daemon.shutdown();
}

#[test]
fn exec_slot_renews_a_daemon_granted_lease_before_releasing_it() {
    let (reader, writer) = std::io::pipe().unwrap();
    let stdin_writer = Arc::new(Mutex::new(Some(writer)));
    let heartbeat_writer = Arc::clone(&stdin_writer);
    let lease_id = "short-ttl-lease";
    let lease = json!({
        "lease_id": lease_id,
        "kind": "build",
        "slot_index": 0,
        "holder_id": "founder",
        "acquired_at": "2026-12-12T00:00:00Z",
        "heartbeat_at": "2026-12-12T00:00:00Z",
        "expires_at": "2026-12-12T00:00:03Z"
    });
    let server = MockUnixRpcServer::start("hb-mock.sock", move |op, _| match op {
        "slot.acquire" | "slot.release" => Ok(lease.clone()),
        "slot.heartbeat" => {
            let writer = heartbeat_writer.lock().unwrap().take();
            if let Some(mut writer) = writer {
                writer.write_all(b"renewed\n").unwrap();
            }
            Ok(lease.clone())
        }
        other => Err(RpcError::new("unknown_op", other)),
    });

    let mut child = ChildGuard::new(
        foreman_cmd()
            .arg("--socket")
            .arg(&server.socket_path)
            .args([
                "exec",
                "--slot",
                "build",
                "--",
                "/bin/sh",
                "-c",
                "read -r _",
            ])
            .stdin(Stdio::from(reader))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let status = child.as_mut().unwrap().wait();
    drop(stdin_writer.lock().unwrap().take());
    let status = status.unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        status.code(),
        Some(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let captured = server.captured.lock().unwrap();
    let [(acquire, _), (heartbeat, renewal), .., (release, released)] = captured.as_slice() else {
        panic!("expected slot acquire, heartbeat and release");
    };
    assert_eq!(acquire, "slot.acquire");
    assert_eq!(heartbeat, "slot.heartbeat");
    assert_eq!(renewal["lease_id"], lease_id);
    assert_eq!(release, "slot.release");
    assert_eq!(released["lease_id"], lease_id);
    assert_eq!(
        captured
            .iter()
            .filter(|(op, _)| op == "slot.release")
            .count(),
        1
    );
}

#[test]
fn doctor_e2e_verifies_all_daemons_peercred_permissions_seatbelt_and_strict_mode() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let mut daemon = InProcessForemand::start_with_github_sync();
    let run_dir = TempDir::new().unwrap();
    fs::set_permissions(run_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let host_dir = TempDir::new().unwrap();
    let write_host_config = |name: &str, contents: &str| {
        let path = host_dir.path().join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    };
    let roles_file = write_host_config(
        "roles.json",
        &json!({
            "version": 1,
            "revision": 1,
            "updated_at": "2026-01-01T00:00:00Z",
            "roles": {
                "implementer": {"model": "sonnet", "effort": "high"},
                "designer": {"model": "haiku"},
                "reviewer": {"model": "sonnet", "effort": "medium"},
                "qa": {"model": "haiku"}
            }
        })
        .to_string(),
    );
    let pair_system_config = write_host_config("pair-system.json", "{}");
    let launchd_system_dir = host_dir.path().join("launchd");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&launchd_system_dir)
        .unwrap();

    let specs: [(&str, &str); 6] = [
        ("broker/broker.sock", "broker.ping"),
        ("relay/relay.sock", "relay.ping"),
        ("reviewer/reviewer.sock", "reviewer.ping"),
        ("qa/qa-lane.sock", "qa.ping"),
        ("qa/qa-founder.sock", "qa.ping"),
        ("diag/diag.sock", "diag.ping"),
    ];
    let mut servers: Vec<MockUnixRpcServer> = specs
        .iter()
        .map(|&(sock_name, expected_op)| {
            let expected = expected_op.to_owned();
            let mirror_root = run_dir.path().canonicalize().unwrap().join("git");
            let socket = run_dir.path().join(sock_name);
            fs::create_dir_all(socket.parent().unwrap()).unwrap();
            MockUnixRpcServer::start_at(socket, move |op, _params| {
                if op != expected {
                    return Err(RpcError::new("unknown_op", format!("unexpected op {op}")));
                }
                Ok(match op {
                    "diag.ping" => json!({ "status": "ok", "mirror_root": mirror_root }),
                    "reviewer.ping" | "qa.ping" => json!({ "ok": true, "leftover_role_keys": [] }),
                    _ => json!({ "ok": true, "op": op }),
                })
            })
        })
        .collect();

    let doctor_command = |socket: &Path, run_dir: &Path| {
        let mut command = foreman_cmd();
        command
            .env("HOME", host_dir.path())
            .env("XDG_CONFIG_HOME", host_dir.path().join("config"))
            .env("XDG_STATE_HOME", host_dir.path().join("state"))
            .env("FOREMAN_E2E_ROLES_FILE", &roles_file)
            .env("FOREMAN_E2E_PAIR_SYSTEM_CONFIG", &pair_system_config)
            .arg("--socket")
            .arg(socket)
            .arg("doctor")
            .arg("--run-dir")
            .arg(run_dir)
            .arg("--skip-tailscale");
        #[cfg(target_os = "macos")]
        command.env("FOREMAN_E2E_LAUNCHD_SYSTEM_DIR", &launchd_system_dir);
        command
    };
    let run_doctor_json = |command: &mut Command| -> (i32, Value) {
        let out = command.arg("--json").output().unwrap();
        let code = out.status.code().expect("process exit code");
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid doctor JSON ({e}): stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, parsed)
    };
    let run_doctor = |extra_args: &[&str]| {
        run_doctor_json(doctor_command(&daemon.socket_path, run_dir.path()).args(extra_args))
    };

    let check_status = |report: &Value, name: &str| -> String {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("missing check {name} in {report}"))["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let (code, report) = run_doctor(&[]);
    assert_eq!(code, EXIT_OK, "all-healthy report={report}");
    assert_eq!(report["ok"], json!(true));
    for required_pass in [
        "foremand_socket",
        "foremand_lane_socket",
        "github_sync",
        "run_dir",
        "sidecar_broker",
        "sidecar_relay",
        "sidecar_reviewer",
        "sidecar_qa_lane",
        "sidecar_qa_founder",
        "sidecar_diag",
        "cow_storage",
        "roles_file",
        "leftover_role_keys",
    ] {
        assert_eq!(
            check_status(&report, required_pass),
            "pass",
            "expected {required_pass} to pass in {report}"
        );
    }
    assert_eq!(report["summary"]["warn"], json!(0), "{report}");
    assert_eq!(report["summary"]["fail"], json!(0), "{report}");
    #[cfg(target_os = "macos")]
    assert_eq!(check_status(&report, "launchd_process_type"), "pass");
    #[cfg(target_os = "macos")]
    assert_eq!(check_status(&report, "macos_seatbelt"), "pass");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(check_status(&report, "macos_seatbelt"), "skip");
    assert_eq!(check_status(&report, "tailscale_funnel"), "skip");

    let (code, report) = run_doctor(&["--strict"]);
    assert_eq!(code, EXIT_OK, "strict all-healthy report={report}");

    let human = doctor_command(&daemon.socket_path, run_dir.path())
        .arg("--skip-seatbelt")
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(EXIT_OK));

    for (env, path, check, status, exit, args) in [
        (
            "FOREMAN_E2E_ROLES_FILE",
            write_host_config("malformed-roles.json", "{"),
            "roles_file",
            "fail",
            EXIT_FINDINGS,
            &[][..],
        ),
        (
            "FOREMAN_E2E_ROLES_FILE",
            host_dir.path().join("missing-roles.json"),
            "roles_file",
            "warn",
            EXIT_FINDINGS,
            &["--strict"],
        ),
        (
            "FOREMAN_E2E_PAIR_SYSTEM_CONFIG",
            write_host_config(
                "leftover-pair-system.json",
                r#"{"implementer_model":"sonnet"}"#,
            ),
            "leftover_role_keys",
            "warn",
            EXIT_OK,
            &[],
        ),
    ] {
        let (code, report) = run_doctor_json(
            doctor_command(&daemon.socket_path, run_dir.path())
                .env(env, &path)
                .args(args),
        );
        assert_eq!(check_status(&report, check), status, "{path:?}: {report}");
        assert_eq!(code, exit, "{path:?}: {report}");
    }

    daemon.block_on(async {
        let _ = foreman_test_support::rpc_ok(
            &daemon.socket_path,
            "route.exhaust",
            json!({ "route": "claude", "reason": "doctor_warn_test", "retry_after_secs": 300 }),
        )
        .await;
    });
    let (code_non_strict, rep_warn) = run_doctor(&["--skip-seatbelt"]);
    assert_eq!(code_non_strict, EXIT_OK, "non-strict warn={rep_warn}");
    assert_eq!(
        check_status(&rep_warn, "host_pressure_and_governor"),
        "warn"
    );
    assert!(rep_warn["summary"]["warn"].as_u64().unwrap() >= 1);

    let (code_strict, rep_strict) = run_doctor(&["--strict", "--skip-seatbelt"]);
    assert_eq!(code_strict, EXIT_FINDINGS, "strict warn={rep_strict}");
    assert_eq!(rep_strict["ok"], json!(false));

    fs::set_permissions(run_dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let (code_ww, rep_ww) = run_doctor(&["--skip-seatbelt"]);
    assert_eq!(code_ww, EXIT_FINDINGS, "world-writable run_dir={rep_ww}");
    assert_eq!(check_status(&rep_ww, "run_dir"), "fail");
    fs::set_permissions(run_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

    let sym_tmp = TempDir::new().unwrap();
    let sym_run = sym_tmp.path().join("run-link");
    std::os::unix::fs::symlink(run_dir.path(), &sym_run).unwrap();
    let (code, sym_rep) =
        run_doctor_json(doctor_command(&daemon.socket_path, &sym_run).arg("--skip-seatbelt"));
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(check_status(&sym_rep, "run_dir"), "fail");

    let ctrl_dir = daemon.socket_path.parent().unwrap();
    fs::set_permissions(ctrl_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let (code_bad_ctrl, rep_bad_ctrl) = run_doctor(&["--skip-seatbelt"]);
    assert_eq!(code_bad_ctrl, EXIT_FINDINGS, "bad ctrl={rep_bad_ctrl}");
    assert_eq!(check_status(&rep_bad_ctrl, "foremand_socket"), "fail");
    fs::set_permissions(ctrl_dir, fs::Permissions::from_mode(0o700)).unwrap();

    fs::set_permissions(&daemon.socket_path, fs::Permissions::from_mode(0o644)).unwrap();
    let (code_bad_perm, rep_bad_perm) = run_doctor(&["--skip-seatbelt"]);
    assert_eq!(code_bad_perm, EXIT_FINDINGS, "bad perm={rep_bad_perm}");
    assert_eq!(check_status(&rep_bad_perm, "foremand_socket"), "fail");
    fs::set_permissions(&daemon.socket_path, fs::Permissions::from_mode(0o600)).unwrap();

    let sym_sock = sym_tmp.path().join("foremand-link.sock");
    std::os::unix::fs::symlink(&daemon.socket_path, &sym_sock).unwrap();
    let (code, sym_sock_rep) =
        run_doctor_json(doctor_command(&sym_sock, run_dir.path()).arg("--skip-seatbelt"));
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(check_status(&sym_sock_rep, "foremand_socket"), "fail");

    let diag_srv = servers.pop().unwrap();
    let diag_sock = diag_srv.socket_path.clone();
    drop(diag_srv);
    let _ = fs::remove_file(&diag_sock);
    let (code_missing, rep_missing) = run_doctor(&["--skip-seatbelt"]);
    assert_eq!(code_missing, EXIT_FINDINGS, "missing diag={rep_missing}");
    assert_eq!(check_status(&rep_missing, "sidecar_diag"), "fail");

    let bad_arg = doctor_command(&daemon.socket_path, Path::new(""))
        .output()
        .unwrap();
    assert_eq!(bad_arg.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let diag_only = MockUnixRpcServer::start("diag-uid.sock", |_, _| Ok(json!({})));
    let wrong_uid = foreman_ipc::current_euid().wrapping_add(1).to_string();
    let sha40 = "a".repeat(40);
    for (bad_uid_val, expected_err) in [
        (wrong_uid.as_str(), "peer UID mismatch"),
        ("not-a-uid", "must be a numeric UID"),
    ] {
        let diag_out = foreman_cmd()
            .env("FOREMAN_DIAG_UID", bad_uid_val)
            .args([
                "run-diagnostic",
                "acme/app",
                "--ref",
                &sha40,
                "--command",
                "true",
                "--diag-socket",
                diag_only.socket_path.to_str().unwrap(),
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            diag_out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "FOREMAN_DIAG_UID={bad_uid_val}"
        );
        let stderr = String::from_utf8_lossy(&diag_out.stderr);
        assert!(
            stderr.contains(expected_err),
            "FOREMAN_DIAG_UID={bad_uid_val} stderr={stderr}"
        );
    }
    assert!(
        diag_only.captured.lock().unwrap().is_empty(),
        "diag server must receive zero RPCs when peer UID verification fails"
    );

    drop(servers);
    daemon.shutdown();
}
