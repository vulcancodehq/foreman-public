//! End-to-end synchronous `foreman` CLI ↔ real `foremand` tests for `--version --json`,
//! online `lint <repo>`, `authority`, `alert`, `founder-notice`, `founder-approval`,
//! `capacity` / `capacity-clear`, `quota`, `route-exhaust`, and `finding`.

use std::fs;

use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::create_fifo;
use foremand::test_support::InProcessForemand;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::run_cli;

#[test]
fn version_flag_supports_human_and_json_and_rejects_extra_flags() {
    let expected = format!(
        "foreman {} (contract 2, snapshot format 1)",
        env!("CARGO_PKG_VERSION")
    );
    for flag in ["--version", "-v", "-V"] {
        let (code, stdout, _stderr) = run_cli(None, &[flag]);
        assert_eq!(code, EXIT_OK);
        assert_eq!(stdout.trim(), expected);
    }

    let (code, stdout, _stderr) = run_cli(None, &["--version", "--json"]);
    assert_eq!(code, EXIT_OK);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(parsed["contract"], 2);
    assert_eq!(parsed["snapshotFormats"], json!([1]));

    let (code, _stdout, _stderr) = run_cli(None, &["--version", "--socket", "/tmp/x"]);
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
}

#[test]
fn online_lint_authority_alert_notice_approval_capacity_quota_and_finding_e2e() {
    let daemon = InProcessForemand::start();
    let sock = daemon.socket_path.as_path();
    let tmp = TempDir::new().unwrap();

    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(
        &cfg_path,
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n",
    )
    .unwrap();
    let (code, _, stderr) = run_cli(
        Some(sock),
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
    );
    assert_eq!(code, EXIT_OK, "register failed: {stderr}");

    daemon.seed_ready_issue("acme/app", 1);
    let (code, stdout, stderr) = run_cli(Some(sock), &["lint", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK, "clean online lint failed: {stdout} {stderr}");
    let lint_ok: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(lint_ok["repo"], "acme/app");
    assert_eq!(lint_ok["configSource"], "repository");
    assert!(lint_ok["findings"].as_array().unwrap().is_empty());

    daemon.send_signed_issue_webhook(
        "acme/app",
        json!({
            "number": 2,
            "state": "open",
            "title": "Broken issue",
            "body": "missing sections",
            "labels": [{"name": "area: core"}, {"name": "priority: p1"}, {"name": "spec: ready"}],
            "milestone": {"title": "v1"},
            "type": {"name": "Task"},
            "updated_at": "2026-12-12T00:00:00Z",
        }),
    );
    let (code, stdout, _) = run_cli(Some(sock), &["lint", "acme/app", "--json"]);
    assert_eq!(code, EXIT_FINDINGS);
    let lint_bad: Value = serde_json::from_str(&stdout).unwrap();
    assert!(!lint_bad["findings"].as_array().unwrap().is_empty());

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "authority",
            "readiness",
            "acme/app",
            "--profile",
            "routine",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["ready"],
        false
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &["authority", "role", "set", "acme/app", "routine", "--json"],
    );
    assert_eq!(code, EXIT_OK, "role set failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["revision"],
        2
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "authority",
            "readiness",
            "acme/app",
            "--profile",
            "routine",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["ready"],
        true
    );

    let expires = "2027-02-14T00:00:00Z";
    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "authority",
            "grant",
            "acme/app",
            "--id",
            "pr-ops",
            "--allow",
            "pr-closure",
            "--expires",
            expires,
            "--subject",
            "1",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "grant failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["revision"],
        3
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "authority",
            "check",
            "acme/app",
            "--action",
            "pr-closure",
            "--subject",
            "1",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["decision"],
        "allow"
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "authority",
            "update",
            "acme/app",
            "--id",
            "pr-ops",
            "--expect-revision",
            "3",
            "--add-allow",
            "issue-closure",
            "--no-goal",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "update failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["revision"],
        4
    );

    let (code, stdout, _) = run_cli(Some(sock), &["authority", "show", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    let shown: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(shown["roles"].as_array().unwrap().len(), 1);
    assert_eq!(shown["grants"].as_array().unwrap().len(), 1);

    let (code, _, stderr) = run_cli(
        Some(sock),
        &[
            "authority",
            "revoke",
            "acme/app",
            "--id",
            "pr-ops",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "revoke failed: {stderr}");

    let (code, _, _) = run_cli(
        Some(sock),
        &[
            "authority",
            "check",
            "acme/app",
            "--action",
            "pr-closure",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);

    let msg_file = tmp.path().join("alert.txt");
    fs::write(&msg_file, "outage detected on primary").unwrap();
    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "alert",
            "acme/app",
            "--key",
            "k1",
            "--message-file",
            msg_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "alert failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "recorded"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &["alert", "acme/app", "--key", "k1", "--check", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "duplicate"
    );

    let big_file = tmp.path().join("huge.txt");
    fs::write(&big_file, vec![b'x'; 1024 * 1024 + 8]).unwrap();
    let (code, _, _) = run_cli(
        Some(sock),
        &[
            "alert",
            "acme/app",
            "--key",
            "k2",
            "--message-file",
            big_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let fifo_path = tmp.path().join("alert.fifo");
    create_fifo(&fifo_path).unwrap();
    let (code, _, _) = run_cli(
        Some(sock),
        &[
            "alert",
            "acme/app",
            "--key",
            "k-fifo",
            "--message-file",
            fifo_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let (code, stdout, _) = run_cli(Some(sock), &["alert", "acme/app", "--list", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["alerts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "founder-notice",
            "acme/app",
            "--cause",
            "blocked-step",
            "--action",
            "implementation-choice",
            "--issue",
            "1",
            "--message",
            "covered by role",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "refused"
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "founder-notice",
            "acme/app",
            "--cause",
            "main-ci-advisory",
            "--message",
            "flaky job",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "founder-notice failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "recorded"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &["founder-notice", "acme/app", "--list", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["notices"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    assert_eq!(
        run_cli(
            Some(sock),
            &[
                "founder-notice",
                "acme/app",
                "--list",
                "--cause",
                "main-ci-advisory"
            ]
        )
        .0,
        EXIT_USAGE_OR_ERROR
    );
    assert_eq!(
        run_cli(
            Some(sock),
            &["founder-approval", "acme/app", "--list", "--request"]
        )
        .0,
        EXIT_USAGE_OR_ERROR
    );
    assert_eq!(
        run_cli(
            Some(sock),
            &["finding", "acme/app", "--list", "--text", "x"]
        )
        .0,
        EXIT_USAGE_OR_ERROR
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "founder-approval",
            "acme/app",
            "--request",
            "--action",
            "spend",
            "--kind",
            "decided-step",
            "--issue",
            "1",
            "--command",
            r#"["echo","ok"]"#,
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "approval request failed: {stderr}");
    let appr: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(appr["action"], "requested");
    let appr_id = appr["request"]["id"].as_str().unwrap().to_owned();

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "founder-approval",
            "acme/app",
            "--delivered",
            &appr_id,
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "delivered"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "founder-approval",
            "acme/app",
            "--authorize",
            &appr_id,
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "authorized"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "founder-approval",
            "acme/app",
            "--execute",
            &appr_id,
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "executed"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &["founder-approval", "acme/app", "--list", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["approvals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (code, _, stderr) = run_cli(
        Some(sock),
        &[
            "quota",
            "set",
            "acme/app",
            "--max-lanes",
            "4",
            "--max-builds",
            "2",
            "--weight",
            "3",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "quota set failed: {stderr}");

    let (code, stdout, _) = run_cli(Some(sock), &["quota", "list", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["quotas"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (code, _, stderr) = run_cli(
        Some(sock),
        &[
            "route-exhaust",
            "--route",
            "claude",
            "--reason",
            "429",
            "--retry-after-secs",
            "600",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "route-exhaust failed: {stderr}");

    let (code, stdout, _) = run_cli(Some(sock), &["capacity", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    let cap: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(cap["route_exhaustions"].as_array().unwrap().len(), 1);
    assert_eq!(cap["quotas"].as_array().unwrap().len(), 1);

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "capacity-clear",
            "--route",
            "claude",
            "--role",
            "implementer",
            "--founder",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["cleared"],
        true
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "finding",
            "acme/app",
            "--issue",
            "1",
            "--text",
            "follow up on retry logic",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "finding failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "recorded"
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &[
            "finding",
            "acme/app",
            "--issue",
            "1",
            "--text",
            "follow up on retry logic",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "refused"
    );

    let (code, stdout, _) = run_cli(Some(sock), &["finding", "acme/app", "--list", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["findings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
