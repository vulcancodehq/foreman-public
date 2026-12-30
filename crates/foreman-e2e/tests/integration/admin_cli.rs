//! End-to-end synchronous `foreman` CLI ↔ real `foremand` tests for `--version --json`,
//! online `lint <repo>`, `authority`, `alert`, `founder-notice`, `founder-approval`,
//! `capacity` / `capacity-clear`, `quota`, `route-exhaust`, and `finding`.

use std::fs;
use std::sync::Arc;

use foreman_contract::schema::validate_command_result;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, NoticeKind};
use foreman_qad::foreman_store::{AuthorityGrantRecord, NoticeRecord};
use foreman_test_support::create_fifo;
use foremand::test_support::{InProcessForemand, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{assert_schema_rejects, run_cli, schema_result};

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
fn retired_governance_history_survives_startup_and_retired_inputs_are_refused() {
    let daemon = InProcessForemand::start();
    let sock = Some(daemon.socket_path.as_path());
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(
        &cfg_path,
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n",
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
        ],
    );
    assert_eq!(code, EXIT_OK, "{stderr}");
    daemon.seed_ready_issue("acme/app", 1);

    let now = daemon.now_unix();
    let store = &daemon.daemon().core().store;
    for (id, actions) in [
        ("mixed", json!(["retry-extension", "main-revert"])),
        ("retired-only", json!(["main-revert"])),
    ] {
        let scope = json!({
            "revision": 1,
            "updated_at": "2026-12-01T00:00:00Z",
            "actions": actions,
            "retry_allowance": 2,
        });
        daemon
            .block_on(store.create_authority_grant_checked(
                AuthorityGrantRecord {
                    grant_id: id.into(),
                    repo: "acme/app".into(),
                    scope: scope.to_string(),
                    granted_by: "founder".into(),
                    expires_at: Some(now + 86_400),
                    revoked_at: None,
                    created_at: now,
                },
                None,
                "2026-12-01T00:00:00Z".into(),
            ))
            .unwrap();
    }
    let notice_id = "founder-notice:main-incident-step:0123456789abcdef01234567";
    daemon
        .block_on(store.upsert_notice(NoticeRecord {
            notice_id: notice_id.into(),
            repo: "acme/app".into(),
            kind: NoticeKind::Health,
            message: "revert merged".into(),
            issue: None,
            pr: None,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        }))
        .unwrap();

    let ok = |args: &[&str]| -> Value {
        let (code, stdout, stderr) = run_cli(sock, args);
        assert_eq!(code, EXIT_OK, "{args:?}: {stderr}");
        serde_json::from_str(&stdout).unwrap()
    };
    let startup = ok(&["bootstrap", "acme/app", "--startup", "--json"]);
    validate_command_result("bootstrap-startup", &startup).unwrap();
    let shown = ok(&["authority", "show", "acme/app", "--json"]);
    assert_eq!(startup["authority"]["grants"], shown["grants"]);
    let mut actions: Vec<_> = shown["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|grant| grant["actions"].to_string())
        .collect();
    actions.sort();
    assert_eq!(
        actions,
        [r#"["main-revert"]"#, r#"["retry-extension","main-revert"]"#]
    );
    let revoked = ok(&[
        "authority",
        "revoke",
        "acme/app",
        "--id",
        "retired-only",
        "--json",
    ]);
    assert_eq!(revoked["grant"]["actions"], json!(["main-revert"]));

    let listed = ok(&["founder-notice", "acme/app", "--list", "--json"]);
    validate_command_result("founder-notice", &listed).unwrap();
    assert_eq!(listed["notices"][0]["cause"], "main-incident-step");
    let acked = ok(&["founder-notice", "--ack", notice_id, "--json"]);
    assert_eq!(acked["acknowledged"], true);

    let body_path = tmp.path().join("body.md");
    fs::write(&body_path, "## Goal\nDo work.\n").unwrap();
    let body = body_path.to_str().unwrap();
    let digest = format!("sha256:{}", "a".repeat(64));
    let create = [
        "issue-write",
        "acme/app",
        "--create",
        "--title",
        "t",
        "--type",
        "Bug",
        "--body-file",
        body,
        "--dry-run",
        "--basis",
    ];
    let decide = [
        "decide",
        "acme/app",
        "1",
        "--question",
        "Q1",
        "--summary",
        "s",
        "--body-file",
        body,
        "--dry-run",
    ];
    for (base, retired) in [
        (
            &["authority", "check", "acme/app"][..],
            &["--action", "main-revert"][..],
        ),
        (&decide, &["--action", "main-revert"]),
        (&decide, &["--founder", "--reland", "2"]),
        (&create, &["incident"]),
        (&create, &["blocking", "--incident", &digest]),
        (&create, &["blocking", "--incident-key", &digest]),
        (
            &["founder-notice", "acme/app", "--message", "m"],
            &["--cause", "main-incident-step"],
        ),
    ] {
        let args = [base, retired].concat();
        let (code, stdout, stderr) = run_cli(sock, &args);
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{args:?}: {stderr}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
        assert!(!stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn online_lint_authority_alert_notice_approval_capacity_quota_and_finding_e2e() {
    let config = "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n";
    let writer = Arc::new(MockTrackerClient::new(1));
    writer.state().config_yaml = Some(config.to_owned());
    let daemon = InProcessForemand::start_with_tracker_write(writer);
    let sock = daemon.socket_path.as_path();
    let tmp = TempDir::new().unwrap();

    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(&cfg_path, config).unwrap();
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
    let recorded = schema_result("alert", &stdout);
    assert_eq!(recorded["action"], "recorded");
    assert_schema_rejects(
        "alert",
        &recorded,
        &["/repo", "/key", "/action", "/dry_run"],
        &[
            ("/action", json!("sent")),
            ("/channel", json!("email")),
            ("/sent_at", json!("today")),
        ],
    );

    let (code, stdout, _) = run_cli(
        Some(sock),
        &["alert", "acme/app", "--key", "k1", "--check", "--json"],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(schema_result("alert", &stdout)["action"], "duplicate");

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "alert",
            "acme/app",
            "--key",
            "k-delivered",
            "--delivered",
            "local",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "alert delivery failed: {stderr}");
    let delivered = schema_result("alert", &stdout);
    assert_eq!(delivered["action"], "delivered");
    assert_eq!(delivered["channel"], "local");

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
    let listed = schema_result("alert", &stdout);
    assert_eq!(listed["alerts"].as_array().unwrap().len(), 2);
    assert_schema_rejects(
        "alert",
        &listed,
        &[
            "/alerts",
            "/alerts/0/repo",
            "/alerts/0/key",
            "/alerts/0/channel",
            "/alerts/0/message",
            "/alerts/0/sent_at",
        ],
        &[
            ("/alerts/0/channel", json!("email")),
            ("/alerts/0/sent_at", json!("today")),
        ],
    );

    let validated = |args: &[&str], exit: i32| -> Value {
        let (code, stdout, stderr) = run_cli(Some(sock), args);
        assert_eq!(code, exit, "{args:?}: {stderr}");
        let result = serde_json::from_str(&stdout).unwrap();
        validate_command_result(args[0], &result)
            .unwrap_or_else(|error| panic!("{args:?} emitted {result}: {error}"));
        result
    };
    assert_eq!(
        validated(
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
            EXIT_FINDINGS
        )["action"],
        "refused"
    );

    assert_eq!(
        validated(
            &[
                "founder-notice",
                "acme/app",
                "--cause",
                "main-ci-advisory",
                "--message",
                "flaky job",
                "--json",
            ],
            EXIT_OK
        )["action"],
        "recorded"
    );

    assert_eq!(
        validated(&["founder-notice", "acme/app", "--list", "--json"], EXIT_OK)["notices"]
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

    let appr = validated(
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
        EXIT_OK,
    );
    assert_eq!(appr["action"], "requested");
    let appr_id = appr["request"]["id"].as_str().unwrap().to_owned();

    for (mode, exit, action) in [
        ("--check", EXIT_OK, "checked"),
        ("--delivered", EXIT_OK, "delivered"),
        ("--authorize", EXIT_OK, "authorized"),
        ("--execute", EXIT_OK, "executed"),
        ("--execute", EXIT_FINDINGS, "refused"),
    ] {
        let result = validated(
            &["founder-approval", "acme/app", mode, &appr_id, "--json"],
            exit,
        );
        assert_eq!(result["action"], action, "{mode}");
    }

    assert_eq!(
        validated(
            &["founder-approval", "acme/app", "--list", "--json"],
            EXIT_OK
        )["approvals"]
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
    let cap = schema_result("capacity", &stdout);
    assert_eq!(cap["route_exhaustions"].as_array().unwrap().len(), 1);
    assert_eq!(cap["quotas"].as_array().unwrap().len(), 1);
    assert_schema_rejects(
        "capacity",
        &cap,
        &[
            "/governor",
            "/quotas",
            "/route_exhaustions",
            "/quotas/0/repo",
            "/quotas/0/weight",
            "/quotas/0/updated_at",
            "/route_exhaustions/0/role",
            "/route_exhaustions/0/harness",
            "/route_exhaustions/0/route",
            "/route_exhaustions/0/reason",
            "/route_exhaustions/0/marked_at",
        ],
        &[
            ("/quotas/0/weight", json!("1")),
            (
                "/route_exhaustions/0/marked_at",
                json!("2026-12-30T00:00:00Z"),
            ),
        ],
    );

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
    let cleared = schema_result("capacity-clear", &stdout);
    assert_eq!(cleared["cleared"], true);
    assert_schema_rejects(
        "capacity-clear",
        &cleared,
        &["/route", "/dry_run", "/cleared", "/cleared_count"],
        &[
            ("/route", json!("")),
            ("/role", json!("reviewer")),
            ("/cleared_count", json!(true)),
        ],
    );

    assert_eq!(
        validated(
            &[
                "finding",
                "acme/app",
                "--issue",
                "1",
                "--text",
                "follow up on retry logic",
                "--json",
            ],
            EXIT_OK
        )["action"],
        "recorded"
    );

    assert_eq!(
        validated(
            &[
                "finding",
                "acme/app",
                "--issue",
                "1",
                "--text",
                "follow up on retry logic",
                "--json",
            ],
            EXIT_FINDINGS
        )["action"],
        "refused"
    );

    assert_eq!(
        validated(&["finding", "acme/app", "--list", "--json"], EXIT_OK)["findings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
