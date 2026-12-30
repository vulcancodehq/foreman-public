//! End-to-end synchronous `foreman` CLI ↔ real in-process `foremand` tests for all
//! 10 tracker write commands, `--body-file` (regular file, stdin `-`, FIFO rejection,
//! >1 MiB rejection), `--dry-run`, `--json`, and exit codes `0 / 1 / 2`.

use std::fs;
use std::sync::Arc;

use foreman_contract::schema::validate_command_result;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::create_fifo;
use foremand::test_support::{InProcessForemand, MockIssue, MockPull, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{assert_schema_rejects, run_cli_with_stdin as run_cli, schema_result};

#[test]
fn tracker_cli_body_file_guards_dry_run_json_and_exit_codes_e2e() {
    let writer = Arc::new(MockTrackerClient::new(200));
    let daemon = InProcessForemand::start_with_tracker_write(writer.clone());
    let sock = daemon.socket_path.as_path();
    let tmp = TempDir::new().unwrap();

    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(
        &cfg_path,
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\nvisual_qa:\n  scenario_dir: docs/scenarios\n  ui_paths:\n    - paths: ['src/ui/**']\n      recipes: ['recipes/ui#main']\ndesign:\n  skill: visual-design\n  sources: ['docs/design.md']\n",
    )
    .unwrap();
    let (code, _, stderr) = run_cli(
        sock,
        &[
            "register",
            "acme/app",
            "--default-branch",
            "main",
            "--default-sha",
            &"a".repeat(40),
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "register failed: {stderr}");

    daemon.seed_ready_issue("acme/app", 1);
    daemon.seed_ready_issue("acme/app", 2);
    let seeded_body = "## Goal\nImplement #1.\n\n## Done when\n- [ ] Passes.\n\n## Out of scope\nNone.\n\n## Choices made\nDirect.\n";
    for number in [1, 2] {
        let issue = MockIssue::task(
            number,
            seeded_body,
            &["area: core", "priority: p1", "spec: ready"],
        );
        writer.seed_issue("acme/app", number, issue);
    }

    let fifo_path = tmp.path().join("body.fifo");
    create_fifo(&fifo_path).unwrap();
    let (code, _, _) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "--create",
            "--basis",
            "blocking",
            "--title",
            "FIFO test",
            "--type",
            "Task",
            "--label",
            "area: core",
            "--label",
            "priority: p1",
            "--body-file",
            fifo_path.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
    assert_eq!(writer.write_count(), 0);

    let oversized = vec![b'x'; 1024 * 1024 + 16];
    let (code, _, _) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "--create",
            "--basis",
            "blocking",
            "--title",
            "Big stdin",
            "--type",
            "Task",
            "--label",
            "area: core",
            "--label",
            "priority: p1",
            "--body-file",
            "-",
            "--dry-run",
            "--json",
        ],
        Some(&oversized),
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let body_path = tmp.path().join("body.md");
    let valid_body = "## Goal\nDo work.\n\n## Done when\n- [ ] Done.\n\n## Out of scope\nNone.\n\n## Choices made\n- Direct.\n";
    fs::write(&body_path, valid_body).unwrap();
    let (code, stdout, stderr) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "--create",
            "--basis",
            "blocking",
            "--title",
            "From regular file",
            "--type",
            "Task",
            "--label",
            "area: core",
            "--label",
            "priority: p1",
            "--body-file",
            body_path.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "dry-run create failed: {stdout} {stderr}");
    let preview = schema_result("issue-write", &stdout);
    assert_eq!(preview["action"], "created");
    assert_schema_rejects(
        "issue-write",
        &preview,
        &["/dry_run", "/repo", "/action", "/reasons"],
        &[
            ("/action", json!("already-filed")),
            ("/planned_ops", json!("gh issue create")),
        ],
    );
    assert_eq!(writer.write_count(), 0);

    let (code, stdout, stderr) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "--create",
            "--basis",
            "blocking",
            "--title",
            "From stdin",
            "--type",
            "Task",
            "--label",
            "area: core",
            "--label",
            "priority: p1",
            "--body-file",
            "-",
            "--json",
        ],
        Some(valid_body.as_bytes()),
    );
    assert_eq!(code, EXIT_OK, "live create failed: {stdout} {stderr}");
    let created_json = schema_result("issue-write", &stdout);
    assert_eq!(created_json["action"], "created");
    assert_eq!(created_json["issue"], 200);
    assert!(writer.write_count() > 0);

    let (code, _, _) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "1",
            "--body-file",
            body_path.to_str().unwrap(),
            "--expect-revision",
            &"f".repeat(64),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);

    let (code, stdout, stderr) = run_cli(
        sock,
        &[
            "issue-write",
            "acme/app",
            "1",
            "--append-question",
            "--owner",
            "coordinator",
            "--body-file",
            "-",
            "--add-label",
            "needs: decision",
            "--json",
        ],
        Some(b"Should we pick option 1?"),
    );
    assert_eq!(code, EXIT_OK, "append-question failed: {stdout} {stderr}");
    let appended = schema_result("issue-write", &stdout);
    assert_schema_rejects(
        "issue-write",
        &appended,
        &["/steps/body", "/steps/gate"],
        &[
            ("/issue", Value::Null),
            ("/steps/body", json!("appended")),
            ("/steps/gate", json!("present")),
        ],
    );
    let rev = appended["revision_after"].as_str().unwrap().to_owned();

    let (code, stdout, _) = run_cli(
        sock,
        &[
            "decide",
            "acme/app",
            "1",
            "--question",
            "Q1",
            "--summary",
            "Pick 1",
            "--body-file",
            "-",
            "--action",
            "implementation-choice",
            "--expect-revision",
            &rev,
            "--json",
        ],
        Some(b"Option 1 works."),
    );
    assert_eq!(code, EXIT_FINDINGS);
    let refused = schema_result("decide", &stdout);
    assert_eq!(refused["status"], "refused");
    assert_schema_rejects(
        "decide",
        &refused,
        &["/authority/kind", "/authority/check"],
        &[
            ("/authority/kind", json!("founder-in-session")),
            ("/authority/check", Value::Null),
        ],
    );

    let (code, stdout, stderr) = run_cli(
        sock,
        &[
            "decide",
            "acme/app",
            "1",
            "--question",
            "Q1",
            "--summary",
            "Pick 1",
            "--body-file",
            "-",
            "--founder",
            "--expect-revision",
            &rev,
            "--json",
        ],
        Some(b"Option 1 works."),
    );
    assert_eq!(code, EXIT_OK, "decide failed: {stdout} {stderr}");
    let dec_json = schema_result("decide", &stdout);
    assert_eq!(dec_json["status"], "answered");
    assert_eq!(dec_json["steps"]["gate"], "removed");
    assert_schema_rejects(
        "decide",
        &dec_json,
        &[
            "/dry_run",
            "/repo",
            "/issue",
            "/status",
            "/steps",
            "/remaining",
            "/reasons",
        ],
        &[
            ("/status", json!("decided")),
            ("/heading", Value::Null),
            ("/authority", json!("founder in session")),
        ],
    );

    let (code, stdout, _) = run_cli(
        sock,
        &[
            "hold",
            "acme/app",
            "1",
            "--until",
            "#2",
            "--reason",
            "wait for #2",
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK);
    let held = schema_result("hold", &stdout);
    assert_eq!(held["status"], "held");
    assert_schema_rejects(
        "hold",
        &held,
        &[
            "/dry_run", "/repo", "/status", "/issue", "/until", "/steps", "/reasons",
        ],
        &[("/reason", Value::Null), ("/steps/link", json!("linked"))],
    );

    daemon.seed_exited_lane_and_pull(
        "acme/app",
        2,
        30,
        (
            true,
            r#"[{"name":"Pair review","state":"SUCCESS","app_id":5678}]"#,
        ),
    );
    let mut pull = MockPull::open("feat/2-work", &"b".repeat(40), vec![2]);
    pull.node["isDraft"] = json!(true);
    writer.seed_pull("acme/app", 30, pull);

    let (code, stdout, _) = run_cli(
        sock,
        &["pr-ready", "acme/app", "30", "--dry-run", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK);
    let ready = schema_result("pr-ready", &stdout);
    assert_eq!(ready["action"], "ready");
    assert_schema_rejects(
        "pr-ready",
        &ready,
        &["/dry_run", "/repo", "/pr", "/action", "/reasons"],
        &[("/planned_ops", json!([["gh", "pr", "ready"]]))],
    );

    let (code, stdout, _) = run_cli(
        sock,
        &["rearm", "acme/app", "--pr", "30", "--dry-run", "--json"],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);
    let rearmed = schema_result("rearm", &stdout);
    assert_eq!(rearmed["results"][0]["action"], "refused");
    assert_schema_rejects(
        "rearm",
        &rearmed,
        &[
            "/repo",
            "/results",
            "/exit_code",
            "/results/0/dry_run",
            "/results/0/pr",
            "/results/0/action",
            "/results/0/reason",
        ],
        &[
            ("/results/0/action", json!("disarmed")),
            ("/exit_code", json!("1")),
            ("/exit_code", json!(99)),
        ],
    );

    let (code, stdout, _) = run_cli(
        sock,
        &["disarm", "acme/app", "--pr", "30", "--dry-run", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK);
    let disarmed = schema_result("disarm", &stdout);
    assert_eq!(disarmed["results"][0]["action"], "skipped");
    assert_schema_rejects(
        "disarm",
        &disarmed,
        &[
            "/repo",
            "/results",
            "/exit_code",
            "/results/0/dry_run",
            "/results/0/pr",
            "/results/0/action",
            "/results/0/reason",
        ],
        &[
            ("/results/0/action", json!("armed")),
            ("/exit_code", json!("0")),
            ("/exit_code", json!(99)),
        ],
    );

    let (code, stdout, _) = run_cli(
        sock,
        &["pr-close", "acme/app", "30", "--founder", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK);
    let closed = schema_result("pr-close", &stdout);
    assert_eq!(closed["action"], "closed");
    assert_schema_rejects(
        "pr-close",
        &closed,
        &[
            "/dry_run",
            "/repo",
            "/pr",
            "/action",
            "/reasons",
            "/disarmed",
        ],
        &[
            ("/disarmed", json!("false")),
            ("/authority", json!("founder in session")),
        ],
    );

    let (code, stdout, stderr) = run_cli(
        sock,
        &["retire", "acme/app", "2", "--founder", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "retire failed: {stdout} {stderr}");
    let retired = schema_result("retire", &stdout);
    assert_eq!(retired["action"], "retired");
    assert_schema_rejects(
        "retire",
        &retired,
        &[
            "/repo",
            "/issue",
            "/action",
            "/dry_run",
            "/reasons",
            "/stopped_active_lane",
        ],
        &[
            ("/action", json!("skipped")),
            ("/authority", json!("founder in session")),
        ],
    );

    let (code, stdout, _) = run_cli(sock, &["design", "acme/app", "1", "--json"], None);
    assert_eq!(code, EXIT_OK);
    let design = schema_result("design", &stdout);
    assert_eq!(design["action"], "reported");
    assert_schema_rejects(
        "design",
        &design,
        &[
            "/version",
            "/repo",
            "/product",
            "/action",
            "/dry_run",
            "/in_flight",
            "/configured",
            "/eligible",
            "/reasons",
            "/design_issues",
            "/scenarios",
        ],
        &[
            ("/in_flight", Value::Null),
            ("/would_create/title", Value::Null),
            ("/would_create/issue_type", Value::Null),
        ],
    );

    let (code, _, _) = run_cli(
        sock,
        &[
            "design",
            "acme/app",
            "1",
            "--file",
            "--action",
            "implementation-choice",
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let (code, stdout, stderr) = run_cli(
        sock,
        &[
            "design",
            "acme/app",
            "1",
            "--file",
            "--founder",
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "design file failed: {stdout} {stderr}");
    let filed = schema_result("design", &stdout);
    assert_eq!(filed["action"], "created");
    assert_schema_rejects(
        "design",
        &filed,
        &[],
        &[("/planned_ops", json!([["gh", "issue", "create"]]))],
    );

    let (code, stdout, _) = run_cli(
        sock,
        &[
            "issue-intake",
            "acme/app",
            "1",
            "--destination",
            "acme/other",
            "--key",
            "dep-1",
            "--action",
            "organization-issue-intake",
            "--existing",
            "9",
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);
    let refused: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refused["action"], "refused");
    validate_command_result("issue-intake", &refused).unwrap();
}
