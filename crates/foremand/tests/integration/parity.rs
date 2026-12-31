use std::sync::Arc;

use foreman_contract::schema::validate_command_result;
use foreman_github::GitHubError;
use foreman_ipc::{SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::{
    ActivityReportResult, ConfigExplainStatus, ERR_FORBIDDEN, ERR_INVALID_PARAMS, ERR_NOT_FOUND,
    HandoverResult, IssueDerivedState, IssueRelationKind, LaneAccount, LaneState,
    MAX_CONTROL_FRAME_BYTES, MergeableLocal, NoticeKind, ProjectBoardStatus, ProjectSyncOpKind,
    ProjectSyncResult, QuestionOwner, RecoveryPromptResult, RepoConfigResult, RepoInitAction,
    RepoInitLabelStatus, RepoInitResult, RepoLanesResult, RepoStateResult, WatchEvent,
};
use foreman_store::test_support::{make_issue, make_relation, make_repo};
use foreman_store::{
    IssueRecord, IssueRelation, LaneRecord, NewFinding, PullRecord, RepoRegistration,
    format_rfc3339_utc,
};
use foreman_test_support::{FixedClock, rpc_err, rpc_ok, rpc_ok_typed};
use foremand::test_support::{
    MockIssue, MockProjectPaging, MockTrackerClient, RecordedCall, test_daemon_config,
};
use foremand::{
    ForemandBuilder, ForemandError, InMemoryBrokerClient, RelationCompleteness, WriteMethod,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

fn call_rpc(socket: &std::path::Path, op: &str, params: Value) -> Result<Value, String> {
    let mut client = SyncUnixRpcClient::connect(
        socket,
        SyncRpcConfig {
            read_timeout: Some(std::time::Duration::from_secs(5)),
            write_timeout: Some(std::time::Duration::from_secs(5)),
            max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            expected_peer_uid: None,
        },
    )
    .map_err(|e| e.to_string())?;
    client.call(op, params).map_err(|e| e.to_string())
}

fn ready_body(issue: u64, sha: &str, refreshed_at: &str) -> String {
    format!(
        "## Goal\nImplement #{issue}.\n\n## Done when\n- [ ] Passes.\n\n\
         ## Out of scope\nNone.\n\n## Choices made\nDirect.\n\n## Foreman\n```yaml\n\
         lane:\n  base: {sha}\n  refreshed_at: {refreshed_at}\n  touches: [src/i_{issue}.rs]\n```\n"
    )
}

#[test]
fn founder_notice_ack_previews_then_closes_only_the_open_founder_notice() {
    let daemon = foremand::test_support::InProcessForemand::start();
    let rpc = |op, params| call_rpc(&daemon.socket_path, op, params).unwrap();
    rpc("repo.register", json!({"repo": "acme/app"}));
    let record = rpc(
        "founder_notice.record",
        json!({
            "repo": "acme/app", "cause": "main-ci-advisory", "message": "Check CI"
        }),
    );
    let id = record["notice"]["notice_id"].as_str().unwrap();
    let list = || rpc("founder_notice.list", json!({}))["notices"].clone();
    let ack = |id: &str, dry_run| {
        rpc(
            "founder_notice.ack",
            json!({"notice_id": id, "dry_run": dry_run}),
        )
    };

    assert_eq!(
        ack(id, true),
        json!({"notice_id": id, "dry_run": true, "acknowledged": true})
    );
    assert_eq!(list()[0]["notice_id"], id);
    assert_eq!(
        ack(id, false),
        json!({"notice_id": id, "dry_run": false, "acknowledged": true})
    );
    assert_eq!(list(), json!([]));
    assert_eq!(ack(id, false)["acknowledged"], false);
    assert_eq!(ack(id, true)["acknowledged"], false);
    assert_eq!(
        ack("founder-notice:main-ci-advisory:missing", false)["acknowledged"],
        false
    );
    let all = rpc("founder_notice.list", json!({"include_acknowledged": true}));
    assert_eq!(all["notices"][0]["acknowledged"], true);

    let other = rpc(
        "notify",
        json!({"repo": "acme/app", "kind": "info", "message": "Other"}),
    );
    assert_eq!(
        ack(other["notice"]["notice_id"].as_str().unwrap(), false)["acknowledged"],
        false
    );
    assert!(
        call_rpc(
            &daemon.socket_path,
            "founder_notice.ack",
            json!({"notice_id": " "})
        )
        .unwrap_err()
        .contains(foreman_protocol::ERR_INVALID_PARAMS)
    );
}

#[tokio::test]
async fn lane_socket_hard_refuses_every_parity_op_with_err_forbidden() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(tmp.path(), None);
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    let lane_sock = cfg.lane_socket_path.clone().unwrap();
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(1_800_000_000)))
        .start()
        .await
        .unwrap();

    let ops = [
        ("repo.state", json!({ "repo": "acme/app" })),
        ("repo.lanes", json!({ "repo": "acme/app" })),
        ("repo.config", json!({ "repo": "acme/app" })),
        ("activity.report", json!({})),
        ("handover.generate", json!({ "repo": "acme/app" })),
        ("recovery_prompt.generate", json!({ "repo": "acme/app" })),
        ("repo.init", json!({ "repo": "acme/app", "dry_run": true })),
        (
            "project.sync",
            json!({ "repo": "acme/app", "project": 1, "dry_run": true }),
        ),
    ];

    for (op, params) in ops {
        let sock = lane_sock.clone();
        let op_owned = op.to_owned();
        let err = tokio::task::spawn_blocking(move || call_rpc(&sock, &op_owned, params))
            .await
            .unwrap()
            .expect_err("lane socket must refuse parity op");
        assert!(
            err.contains(ERR_FORBIDDEN),
            "op={op} expected {ERR_FORBIDDEN}, got: {err}"
        );
    }

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn config_explain_reports_roles_file_values_and_errors() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_daemon_config(tmp.path(), None);
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(1_800_000_000)))
        .start()
        .await
        .unwrap();
    let sock = daemon.socket_path();
    foreman_test_support::rpc_ok(
        sock,
        "repo.register",
        json!({
            "repo":"acme/app",
            "config_yaml":"contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nimplementer:\n  fallbacks:\n    - name: metered\n      provider: openrouter\n      harness: codex\n      model: qwen/qwen3-coder\n      effort: high\n"
        }),
    )
    .await;

    let path = tmp.path().join("etc/foreman/roles.json");
    let expected = [
        ("implementer.route", json!("claude")),
        ("implementer.model", json!("sonnet")),
        ("implementer.effort", json!("low")),
        ("designer.model", json!("haiku")),
        ("designer.effort", Value::Null),
    ];
    for present in [false, true] {
        if present {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, json!({
                "version":1, "revision":1, "updated_at":format_rfc3339_utc(1_800_000_000),
                "roles":{"implementer":{"model":"sonnet","effort":"low"},"designer":{"model":"haiku"}}
            }).to_string()).unwrap();
        }
        let result: RepoConfigResult = rpc_ok_typed(
            sock,
            "repo.config",
            json!({"repo":"acme/app","explain":true}),
        )
        .await;
        assert_eq!(result.status, ConfigExplainStatus::Ok, "{:?}", result.error);
        for (key, value) in &expected {
            let row = result
                .rows
                .iter()
                .find(|row| row.key == *key)
                .unwrap_or_else(|| panic!("missing {key} explain row"));
            assert_eq!(row.source, path.display().to_string());
            if present {
                assert_eq!(&row.value, value);
                assert!(row.error.is_none());
            } else {
                assert!(row.value.is_null());
                assert!(
                    row.error
                        .as_ref()
                        .is_some_and(|err| err.contains(path.to_str().unwrap()))
                );
            }
        }
    }
    let mut roles: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    roles["roles"]["implementer"] = json!({
        "claude":{"model":"sonnet","effort":"low"},
        "agy":{"model":"gemini-4-carbon","effort":"high"}
    });
    std::fs::write(&path, roles.to_string()).unwrap();
    for route in ["claude", "codex"] {
        foreman_test_support::rpc_ok(
            sock,
            "route.exhaust",
            json!({"route":route,"reason":"quota","retry_after_secs":300}),
        )
        .await;
    }
    for (requested, selected, model, effort) in [
        (None, json!("agy"), json!("gemini-4-carbon"), json!("high")),
        (
            Some("agy"),
            json!("agy"),
            json!("gemini-4-carbon"),
            json!("high"),
        ),
        (Some("codex"), Value::Null, Value::Null, Value::Null),
        (
            Some("openrouter"),
            json!("metered"),
            json!("qwen/qwen3-coder"),
            json!("high"),
        ),
    ] {
        let reply: RepoConfigResult = rpc_ok_typed(
            sock,
            "repo.config",
            json!({"repo":"acme/app","explain":true,"route":requested}),
        )
        .await;
        for (key, value) in [
            ("implementer.route", selected),
            ("implementer.model", model),
            ("implementer.effort", effort),
            ("implementer.claude.model", json!("sonnet")),
            ("implementer.agy.effort", json!("high")),
        ] {
            let row = reply.rows.iter().find(|row| row.key == key).unwrap();
            assert_eq!(row.value, value, "{key} for {requested:?}");
            if requested == Some("openrouter")
                && !key.starts_with("implementer.claude.")
                && !key.starts_with("implementer.agy.")
            {
                assert_eq!(row.source, ".github/foreman.yml");
            } else {
                assert_eq!(row.source, path.display().to_string());
            }
            if value.is_null() {
                assert!(
                    row.error
                        .as_ref()
                        .is_some_and(|err| err.contains("codex") && err.contains("roles.json"))
                );
            } else {
                assert!(row.error.is_none());
            }
        }
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn config_explain_applies_scoped_marks_and_reports_provider_errors() {
    let tmp = TempDir::new().unwrap();
    let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(1_800_000_000)))
        .start()
        .await
        .unwrap();
    let sock = daemon.socket_path();
    let roles_path = tmp.path().join("etc/foreman/roles.json");
    std::fs::create_dir_all(roles_path.parent().unwrap()).unwrap();
    let roles = json!({
        "version": 1, "revision": 1, "updated_at": format_rfc3339_utc(1_800_000_000),
        "roles": {"implementer": {"model": "sonnet", "effort": "low"}}
    });
    std::fs::write(&roles_path, roles.to_string()).unwrap();
    let providers_path = tmp.path().join("etc/foreman/providers.json");
    let providers = json!({"version": 1, "providers": {
        "opencode": {"base_url": "https://opencode.test", "credential_key": "OPENCODE_API_KEY"},
        "openkodo": {"base_url": "https://openkodo.test", "credential_key": "OPENKODO_API_KEY"},
    }})
    .to_string();
    let fallbacks = |routes: &[(&str, &str)]| {
        let routes: String = routes
            .iter()
            .map(|(name, provider)| {
                let model = match *name {
                    "malformed" => "bad..model",
                    _ => "'@preset/deepseek-only'",
                };
                format!(
                    "    - {{name: {name}, provider: {provider}, harness: claude, model: {model}}}\n"
                )
            })
            .collect();
        json!({"repo": "acme/app", "config_yaml": format!(
            "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nimplementer:\n  fallbacks:\n{routes}"
        )})
    };
    let routed = [
        ("open-weights", "opencode"),
        ("open-weights-backup", "opencode"),
        ("kodo", "openkodo"),
    ];
    let yml = ".github/foreman.yml";
    let providers_source = providers_path.to_str().unwrap();
    for (file, routes, mark, expected) in [
        (&*providers, &routed[..], None, Ok("open-weights")),
        (
            &providers,
            &routed,
            Some("route:open-weights"),
            Ok("open-weights-backup"),
        ),
        (&providers, &routed, Some("provider:opencode"), Ok("kodo")),
        (
            &providers,
            &[("open-weights", "absent")],
            None,
            Err((yml, "absent")),
        ),
        (
            &providers,
            &[("malformed", "opencode")],
            None,
            Err((yml, "bad..model")),
        ),
        (
            "{",
            &routed,
            None,
            Err((providers_source, providers_source)),
        ),
    ] {
        std::fs::write(&providers_path, file).unwrap();
        foreman_test_support::rpc_ok(sock, "repo.register", fallbacks(routes)).await;
        if let Some(mark) = mark {
            let params = json!({"route": mark, "reason": "quota", "retry_after_secs": 300});
            foreman_test_support::rpc_ok(sock, "route.exhaust", params).await;
        } else {
            for route in ["route:open-weights", "provider:opencode"] {
                let params = json!({"route": route, "founder": true});
                foreman_test_support::rpc_ok(sock, "capacity.clear", params).await;
            }
        }
        let reply: RepoConfigResult = rpc_ok_typed(
            sock,
            "repo.config",
            json!({"repo": "acme/app", "explain": true, "route": "open-weights"}),
        )
        .await;
        let row = reply
            .rows
            .iter()
            .find(|row| row.key == "implementer.route")
            .unwrap();
        match expected {
            Ok(route) => {
                assert_eq!((&row.value, row.source.as_str()), (&json!(route), yml));
                assert!(row.error.is_none());
            }
            Err((source, reason)) => {
                assert_eq!((&row.value, row.source.as_str()), (&Value::Null, source));
                assert!(row.error.as_ref().unwrap().contains(reason), "{row:?}");
            }
        }
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn config_explain_attributes_host_routes_to_the_roles_file() {
    let tmp = TempDir::new().unwrap();
    let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(1_800_000_000)))
        .start()
        .await
        .unwrap();
    let sock = daemon.socket_path();
    let etc = tmp.path().join("etc/foreman");
    std::fs::create_dir_all(&etc).unwrap();
    let roles_path = etc.join("roles.json");
    let roles_source = roles_path.to_str().unwrap();
    let yml = ".github/foreman.yml";
    let config = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n";
    let fallbacks = format!(
        "{config}implementer:\n  fallbacks:\n    - {{name: open-weights, provider: openrouter, harness: claude, model: repo/m}}\n    - {{name: metered, provider: openrouter, harness: claude, model: repo/m}}\n"
    );
    let host = json!({"open-weights": {"provider": "openrouter", "model": "@preset/m"}});
    let mut mixed = host.clone();
    mixed["claude"] = json!({"model": "sonnet", "effort": "low"});
    let mut unknown = host.clone();
    unknown["open-weights"]["provider"] = json!("absent");
    for (implementer, yaml, route, source, expected) in [
        (
            &host,
            config,
            None,
            roles_source,
            Ok(("open-weights", "@preset/m")),
        ),
        (
            &host,
            config,
            Some("primary"),
            roles_source,
            Err("no native primary"),
        ),
        (
            &host,
            &fallbacks,
            Some("open-weights"),
            roles_source,
            Ok(("open-weights", "@preset/m")),
        ),
        (
            &host,
            &fallbacks,
            Some("metered"),
            yml,
            Ok(("metered", "repo/m")),
        ),
        (&host, &fallbacks, Some("absent"), yml, Err("absent")),
        (
            &mixed,
            &fallbacks,
            None,
            roles_source,
            Ok(("claude", "sonnet")),
        ),
        (
            &mixed,
            &fallbacks,
            Some("open-weights"),
            roles_source,
            Ok(("open-weights", "@preset/m")),
        ),
        (
            &unknown,
            config,
            Some("open-weights"),
            roles_source,
            Err("absent"),
        ),
    ] {
        let roles = json!({
            "version": 1, "revision": 1, "updated_at": "", "roles": {"implementer": implementer},
        });
        std::fs::write(&roles_path, roles.to_string()).unwrap();
        foreman_test_support::rpc_ok(
            sock,
            "repo.register",
            json!({"repo": "acme/app", "config_yaml": yaml}),
        )
        .await;
        let reply: RepoConfigResult = rpc_ok_typed(
            sock,
            "repo.config",
            json!({"repo": "acme/app", "explain": true, "route": route}),
        )
        .await;
        let row = |key: &str| reply.rows.iter().find(|row| row.key == key);
        let selected = row("implementer.route").unwrap();
        assert_eq!(selected.source, source, "{implementer} {route:?}");
        match expected {
            Ok((name, model)) => {
                assert_eq!(selected.value, name, "{implementer} {route:?}");
                assert_eq!(row("implementer.model").unwrap().value, model);
            }
            Err(reason) => assert!(selected.error.as_ref().unwrap().contains(reason)),
        }
        let listed = row("implementer.open-weights.model").map(|row| &row.value);
        assert_eq!(listed.is_some(), implementer == &mixed);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn parity_state_lanes_config_activity_handover_and_recovery_prompt_handlers() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_daemon_config(tmp.path(), None);
    let founder_sock = cfg.socket_path.clone();
    let now_unix = 1_800_000_000i64;
    let today = format_rfc3339_utc(now_unix);
    let sha = "a".repeat(40);

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(now_unix)))
        .start()
        .await
        .unwrap();

    let core = daemon.core();
    let valid_yaml = "\
contract: 2
areas: [core]
control_issue: 99
merge:
  method: squash
  auto: true
  required_checks: [Pair review]
";
    core.set_relation_completeness("acme/app", RelationCompleteness::complete());
    core.store
        .register_repo(RepoRegistration {
            repo: "acme/app".into(),
            checkout_path: Some("/tmp/acme-app".into()),
            default_branch: Some("main".into()),
            default_sha: Some(sha.clone()),
            config_yaml: Some(valid_yaml.into()),
            config_sha: Some(sha.clone()),
        })
        .await
        .unwrap();
    core.store
        .register_repo(RepoRegistration {
            repo: "acme/nocfg".into(),
            checkout_path: None,
            default_branch: Some("main".into()),
            default_sha: None,
            config_yaml: None,
            config_sha: None,
        })
        .await
        .unwrap();

    for (repo, code) in [
        ("acme/missing", ERR_NOT_FOUND),
        ("acme/app", ERR_INVALID_PARAMS),
    ] {
        let error = rpc_err(
            &founder_sock,
            "project.sync",
            json!({ "repo": repo, "project": 7 }),
        )
        .await;
        assert_eq!(error.code, code, "{repo}");
    }

    let q_body = "## Goal\nNeeds decision.\n\n## Done when\n- [ ] Decided.\n\n\
                  ## Out of scope\nNone.\n\n## Choices made\n\
                  ### Decision needed, 2026-12-12 (Q1; founder)\nChoose option A or B?\n";
    for rec in [
        IssueRecord {
            repo: "acme/app".into(),
            number: 1,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Ready task".into(),
            body: ready_body(1, &sha, &today),
            labels: vec![
                "area: core".into(),
                "priority: p1".into(),
                "spec: ready".into(),
            ],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
        IssueRecord {
            repo: "acme/app".into(),
            number: 2,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Running task".into(),
            body: ready_body(2, &sha, &today),
            labels: vec![
                "area: core".into(),
                "priority: p1".into(),
                "spec: ready".into(),
            ],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
        IssueRecord {
            repo: "acme/app".into(),
            number: 3,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Gated question".into(),
            body: q_body.into(),
            labels: vec![
                "area: core".into(),
                "priority: p2".into(),
                "spec: draft".into(),
                "needs: decision".into(),
            ],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
    ] {
        core.store.upsert_issue(rec).await.unwrap();
    }

    core.store
        .insert_lane(LaneRecord {
            attempt_id: Uuid::new_v4().to_string(),
            repo: "acme/app".into(),
            issue: 2,
            attempt_num: 1,
            state: LaneState::Running,
            route: "primary".into(),
            account: LaneAccount::Primary,
            skill: None,
            role_selection: None,
            pid: Some(12345),
            start_time_ns: Some(1),
            thread_id: Some("t-2".into()),
            workspace_path: None,
            port_base: None,
            capability_id: None,
            token_sha256: None,
            token_exp_unix: None,
            pr_number: Some(20),
            exit_cause: None,
            started_at: now_unix - 120,
            ended_at: None,
            retirement: None,
            spawn_attempted: true,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();
    core.store
        .insert_lane(LaneRecord {
            attempt_id: Uuid::new_v4().to_string(),
            repo: "acme/app".into(),
            issue: 9,
            attempt_num: 1,
            state: LaneState::Exited,
            route: "primary".into(),
            account: LaneAccount::Primary,
            skill: None,
            role_selection: None,
            pid: None,
            start_time_ns: None,
            thread_id: None,
            workspace_path: None,
            port_base: None,
            capability_id: None,
            token_sha256: None,
            token_exp_unix: None,
            pr_number: None,
            exit_cause: Some("done".into()),
            started_at: now_unix - 300,
            ended_at: Some(now_unix - 200),
            retirement: None,
            spawn_attempted: true,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();

    core.store
        .upsert_pull(PullRecord {
            repo: "acme/app".into(),
            number: 20,
            head_sha: "b".repeat(40),
            base_sha: sha.clone(),
            merge_base_sha: None,
            branch: "feat/2-running".into(),
            state: "open".into(),
            draft: false,
            auto_merge: true,
            mergeable_local: MergeableLocal::Clean,
            conflicting_files: None,
            checks_json: "[]".into(),
            reviews_json: "[]".into(),
            closing_issues: vec![2],
            updated_at: now_unix,
        })
        .await
        .unwrap();

    core.emit_notice(foreman_protocol::NotifyParams {
        repo: "acme/app".into(),
        kind: NoticeKind::Warning,
        message: "Check queue health".into(),
        issue: Some(2),
        pr: None,
        dry_run: false,
    })
    .await
    .unwrap();
    core.emit_event(WatchEvent::LaneStarted {
        repo: "acme/app".into(),
        issue: 2,
        attempt_id: Uuid::new_v4(),
        account: LaneAccount::Primary,
        ts_unix: now_unix - 60,
    })
    .await
    .unwrap();
    core.store
        .insert_finding_if_unique(NewFinding {
            repo: "acme/app".into(),
            issue: Some(2),
            category: "review".into(),
            message: "Non-blocking follow-up note".into(),
            created_at: format_rfc3339_utc(now_unix - 30),
        })
        .await
        .unwrap();

    let sock = founder_sock.clone();
    let state_val = tokio::task::spawn_blocking(move || {
        call_rpc(&sock, "repo.state", json!({ "repo": "acme/app" }))
    })
    .await
    .unwrap()
    .unwrap();
    let state: RepoStateResult = serde_json::from_value(state_val).unwrap();
    assert_eq!(state.repo, "acme/app");
    assert!(!state.has_invalid);
    assert_eq!(state.issues.len(), 3);
    assert_eq!(
        state.issues.iter().find(|i| i.number == 1).unwrap().state,
        IssueDerivedState::Ready
    );
    assert_eq!(
        state.issues.iter().find(|i| i.number == 2).unwrap().state,
        IssueDerivedState::InReview
    );
    assert_eq!(
        state.issues.iter().find(|i| i.number == 3).unwrap().state,
        IssueDerivedState::Gated
    );

    let sock = founder_sock.clone();
    let active_lanes: RepoLanesResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "repo.lanes", json!({ "repo": "acme/app" }))
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(active_lanes.lanes.len(), 1);
    assert_eq!(active_lanes.lanes[0].issue, 2);

    let sock = founder_sock.clone();
    let all_lanes: RepoLanesResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.lanes",
                json!({ "repo": "acme/app", "all": true }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(all_lanes.lanes.len(), 2);

    let sock = founder_sock.clone();
    let cfg_ok: RepoConfigResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.config",
                json!({ "repo": "acme/app", "explain": true }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cfg_ok.status, ConfigExplainStatus::Ok);
    assert!(
        cfg_ok
            .rows
            .iter()
            .any(|r| r.key == "pair.auto_merge" && r.value == "squash")
    );
    assert!(
        cfg_ok
            .rows
            .iter()
            .any(|r| r.key == "pair.post_as" && r.value == "bot")
    );
    assert!(
        cfg_ok
            .rows
            .iter()
            .any(|r| r.key == "lanes.max_parallel" && r.source == "default")
    );

    let sock = founder_sock.clone();
    let cfg_missing: RepoConfigResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "repo.config", json!({ "repo": "acme/nocfg" }))
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cfg_missing.status, ConfigExplainStatus::Missing);

    let sock = founder_sock.clone();
    let act: ActivityReportResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "activity.report",
                json!({ "repo": "acme/app", "limit": 1 }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert!(act.truncated);
    assert_eq!(act.total_lanes.total, 1);
    assert_eq!(act.total_events, 1);

    let sock = founder_sock.clone();
    let handover: HandoverResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "handover.generate", json!({ "repo": "acme/app" }))
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(handover.active_lanes.len(), 1);
    assert_eq!(handover.pull_requests.len(), 1);
    assert_eq!(handover.open_notices.len(), 1);
    assert_eq!(handover.open_questions.len(), 1);
    assert_eq!(handover.open_questions[0].id.as_deref(), Some("Q1"));
    assert_eq!(handover.open_questions[0].owner, QuestionOwner::Founder);
    assert_eq!(handover.findings.len(), 1);
    assert!(handover.markdown.contains("# Foreman handover: acme/app"));

    let sock = founder_sock.clone();
    let recovery: RecoveryPromptResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "recovery_prompt.generate",
                json!({ "repo": "acme/app" }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(recovery.repo, "acme/app");
    assert!(recovery.prompt.contains("Repository: acme/app"));
    assert!(recovery.prompt.contains("# Foreman handover: acme/app"));

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn handover_and_recovery_prompt_return_newest_goal_findings_and_disclose_truncation() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_daemon_config(tmp.path(), None);
    let sock = cfg.socket_path.clone();
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(1_800_000_000)))
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let store = &core.store;
    for repo in ["acme/app", "acme/quiet"] {
        let mut record = make_repo(repo);
        record.config_yaml = Some(
            "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n"
                .into(),
        );
        store.upsert_repo(record).await.unwrap();
        core.set_relation_completeness(repo, RelationCompleteness::complete());
    }
    for number in [1, 10, 11, 12] {
        store
            .upsert_issue(make_issue("acme/app", number, "open"))
            .await
            .unwrap();
    }
    store
        .replace_issue_relations(
            "acme/app",
            vec![make_relation(10, 11, IssueRelationKind::SubIssue)],
        )
        .await
        .unwrap();

    let outside = (0..201).map(|n| (Some(1), format!("outside-{n}")));
    let inside = (0..200).map(|n| (Some(11), format!("inside-{n}")));
    for (issue, message) in std::iter::once((Some(12), "single".to_owned()))
        .chain([(Some(10), "epic".to_owned())])
        .chain(outside)
        .chain(inside)
        .chain([(None, "repository-wide".to_owned())])
    {
        store
            .insert_finding_if_unique(NewFinding {
                repo: "acme/app".into(),
                issue,
                category: "review".into(),
                message,
                created_at: format_rfc3339_utc(1_800_000_000),
            })
            .await
            .unwrap()
            .unwrap();
    }

    let newest_inside: Vec<_> = std::iter::once("repository-wide".to_owned())
        .chain((1..200).rev().map(|n| format!("inside-{n}")))
        .collect();
    let goal = |select: Value| Some(json!({ "version": 1, "select": select }));
    for (case, repo, goal, expected, truncated) in [
        (
            "goal over the cap",
            "acme/app",
            goal(json!({ "under": 10 })),
            newest_inside.clone(),
            true,
        ),
        (
            "repository over the cap",
            "acme/app",
            None,
            newest_inside,
            true,
        ),
        (
            "goal under the cap",
            "acme/app",
            goal(json!({ "issue": 12 })),
            vec!["repository-wide".to_owned(), "single".to_owned()],
            false,
        ),
        (
            "empty goal scope",
            "acme/app",
            goal(json!({ "all": [{ "issue": 1 }, { "issue": 12 }] })),
            Vec::new(),
            false,
        ),
        (
            "empty goal scope under an epic",
            "acme/app",
            goal(json!({ "all": [{ "under": 10 }, { "issue": 12 }] })),
            Vec::new(),
            false,
        ),
        (
            "repository without findings",
            "acme/quiet",
            None,
            Vec::new(),
            false,
        ),
    ] {
        let params = json!({ "repo": repo, "goal": goal });
        let handover = rpc_ok(&sock, "handover.generate", params.clone()).await;
        let recovery = rpc_ok(&sock, "recovery_prompt.generate", params).await;
        for report in [&handover, &recovery["handover"]] {
            let messages: Vec<_> = report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|finding| finding["message"].as_str().unwrap())
                .collect();
            assert_eq!(messages, expected, "{case}");
            assert_eq!(
                report.get("findings_truncated"),
                truncated.then_some(&Value::Bool(true)),
                "{case}"
            );
            validate_command_result("v2-handover", report)
                .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        }
        for text in [&handover["markdown"], &recovery["prompt"]] {
            assert_eq!(
                text.as_str().unwrap().contains("- Truncated:"),
                truncated,
                "{case}"
            );
        }
    }

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn parity_repo_init_and_project_sync_dry_run_and_live_mock() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_daemon_config(tmp.path(), None);
    let founder_sock = cfg.socket_path.clone();
    let now_unix = 1_800_000_000i64;
    let today = format_rfc3339_utc(now_unix);
    let sha = "a".repeat(40);

    let board_items = vec![
        json!({
            "id": "PVTI_existing_1",
            "isArchived": false,
            "fieldValueByName": { "optionId": "Backlog" },
            "content": {
                "__typename": "Issue",
                "number": 1,
                "state": "OPEN",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
        json!({
            "id": "PVTI_closed_5",
            "isArchived": false,
            "content": {
                "__typename": "Issue",
                "number": 5,
                "state": "CLOSED",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
        json!({
            "id": "PVTI_archived_6",
            "isArchived": true,
            "content": {
                "__typename": "Issue",
                "number": 6,
                "state": "OPEN",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
        json!({
            "id": "PVTI_current_7",
            "isArchived": false,
            "fieldValueByName": { "optionId": "Done" },
            "content": {
                "__typename": "Issue",
                "number": 7,
                "state": "CLOSED",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
    ];
    let mock = Arc::new(MockTrackerClient::new(100));
    {
        let mut state = mock.state();
        state.labels = vec!["priority: p0".into(), "spec: ready".into()];
        state.project.id = "PVT_board_1".into();
        state.project.items.clone_from(&board_items);
    }

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(now_unix)))
        .with_tracker_write(mock.clone())
        .start()
        .await
        .unwrap();

    let sock = founder_sock.clone();
    let init_dry: RepoInitResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.init",
                json!({ "repo": "acme/app", "areas": ["core"], "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(init_dry.action, RepoInitAction::Previewed);
    assert!(!init_dry.registered);
    assert_eq!(mock.write_count(), 0);
    assert!(
        init_dry
            .labels
            .iter()
            .any(|l| l.name == "priority: p0" && l.status == RepoInitLabelStatus::Present)
    );
    assert!(
        init_dry
            .labels
            .iter()
            .any(|l| l.name == "area: core" && l.status == RepoInitLabelStatus::WouldCreate)
    );

    let sock = founder_sock.clone();
    let init_live: RepoInitResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.init",
                json!({ "repo": "acme/app", "areas": ["core"], "dry_run": false }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(init_live.action, RepoInitAction::Initialized);
    assert!(init_live.registered);
    let writes_after_first = mock.write_count();
    assert!(writes_after_first > 0);

    let sock = founder_sock.clone();
    let init_second: RepoInitResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.init",
                json!({ "repo": "acme/app", "areas": ["core"], "dry_run": false }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(init_second.action, RepoInitAction::AlreadyInitialized);
    assert_eq!(mock.write_count(), writes_after_first);

    daemon
        .core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    daemon
        .core()
        .store
        .register_repo(RepoRegistration {
            repo: "acme/app".into(),
            checkout_path: None,
            default_branch: Some("main".into()),
            default_sha: Some(sha.clone()),
            config_yaml: Some(
                "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n"
                    .into(),
            ),
            config_sha: Some(sha.clone()),
        })
        .await
        .unwrap();
    for num in [1u64, 2] {
        mock.seed_issue("acme/app", num, MockIssue::task(num, "", &[]));
        daemon
            .core()
            .store
            .upsert_issue(IssueRecord {
                repo: "acme/app".into(),
                number: num,
                state: "open".into(),
                issue_type: Some("Task".into()),
                title: format!("Issue #{num}"),
                body: ready_body(num, &sha, &today),
                labels: vec![
                    "area: core".into(),
                    "priority: p1".into(),
                    "spec: ready".into(),
                ],
                milestone: Some("v1".into()),
                updated_at: now_unix,
                foreman_block_json: None,
            })
            .await
            .unwrap();
    }

    let writes_before = mock.write_count();
    let sock = founder_sock.clone();
    let sync_dry: ProjectSyncResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "project.sync",
                json!({ "repo": "acme/app", "project": 7, "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(sync_dry.project_id, "PVT_board_1");
    assert_eq!(sync_dry.failed_count, 0);
    assert_eq!(mock.write_count(), writes_before);
    assert!(sync_dry.entries.iter().any(|e| e.issue == 1
        && e.kind == ProjectSyncOpKind::Set
        && e.status == Some(ProjectBoardStatus::Ready)));
    assert!(sync_dry.entries.iter().any(|e| e.issue == 2
        && e.kind == ProjectSyncOpKind::AddAndSet
        && e.status == Some(ProjectBoardStatus::Ready)));
    assert!(sync_dry.entries.iter().any(|e| e.issue == 5
        && e.kind == ProjectSyncOpKind::Set
        && e.status == Some(ProjectBoardStatus::Done)));
    for issue in [6, 7] {
        assert!(
            sync_dry
                .entries
                .iter()
                .any(|e| e.issue == issue && e.kind == ProjectSyncOpKind::Skipped)
        );
    }

    let sock = founder_sock.clone();
    let sync_live: ProjectSyncResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "project.sync",
                json!({ "repo": "acme/app", "project": 7, "dry_run": false }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(sync_live.failed_count, 0);
    for (issue, kind) in [
        (1, ProjectSyncOpKind::Set),
        (5, ProjectSyncOpKind::Set),
        (7, ProjectSyncOpKind::Skipped),
    ] {
        assert!(
            sync_live
                .entries
                .iter()
                .any(|e| e.issue == issue && e.kind == kind),
            "issue #{issue} should have operation {kind:?}"
        );
    }
    {
        let mut mutations = 0;
        let mut updated_items = Vec::new();
        for call in mock.calls() {
            let (query, vars, inline) = match call {
                RecordedCall::GraphqlQuery(query, vars) => (query, vars, "acme"),
                RecordedCall::GraphqlMutation { query, variables } => {
                    mutations += 1;
                    if let Some(item) = variables["itemId"].as_str() {
                        updated_items.push(item.to_owned());
                    }
                    (query, variables, "PVT_board_1")
                }
                _ => continue,
            };
            assert!(!query.contains(inline));
            assert!(vars.is_object());
        }
        assert_eq!(mutations, 4);
        updated_items.sort_unstable();
        assert_eq!(
            updated_items,
            ["PVTI_added_100", "PVTI_closed_5", "PVTI_existing_1"]
        );
    }

    for (issue, item_prefix, reported_id) in [
        (1, "PVTI_existing_1", Some("PVTI_existing_1")),
        (2, "PVTI_added_", None),
    ] {
        mock.state().project.items.clone_from(&board_items);
        mock.fail_when(move |call| {
            matches!(call, RecordedCall::GraphqlMutation { variables, .. }
                if variables["itemId"].as_str().is_some_and(|id| id.starts_with(item_prefix)))
        });
        let failed: ProjectSyncResult = rpc_ok_typed(
            &founder_sock,
            "project.sync",
            json!({ "repo": "acme/app", "project": 7, "dry_run": false }),
        )
        .await;
        assert_eq!(failed.failed_count, 1);
        let entry = failed
            .entries
            .iter()
            .find(|entry| entry.issue == issue)
            .unwrap();
        assert_eq!(entry.kind, ProjectSyncOpKind::Failed);
        assert_eq!(entry.item_id.as_deref(), reported_id);
    }

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn parity_review_regressions_pagination_422_active_lanes_under_and_parked_armed() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_daemon_config(tmp.path(), None);
    let founder_sock = cfg.socket_path.clone();
    let now_unix = 1_800_000_000i64;
    let refreshed = format_rfc3339_utc(now_unix);
    let sha = "a".repeat(40);

    let board_items = vec![
        json!({
            "id": "PVTI_1",
            "isArchived": false,
            "content": {
                "__typename": "Issue",
                "number": 1,
                "state": "OPEN",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
        json!({
            "id": "PVTI_2",
            "isArchived": false,
            "content": {
                "__typename": "Issue",
                "number": 2,
                "state": "OPEN",
                "repository": { "nameWithOwner": "acme/app" }
            }
        }),
    ];
    let mock = Arc::new(MockTrackerClient::new(100));
    {
        let mut state = mock.state();
        state.labels = ["priority: p0", "priority: p1", "spec: ready"]
            .map(str::to_owned)
            .into();
        state.label_page_size = Some(1);
        state.project.id = "PVT_board_1".into();
        state.project.items = board_items;
        state.project.paging = Some(MockProjectPaging::PageSize(1));
    }
    mock.override_response(Arc::new(|_, _, call| {
        let body = match call {
            RecordedCall::Rest {
                method: WriteMethod::Post,
                path,
                body,
            } if path.ends_with("/labels") => body.as_ref()?,
            _ => return None,
        };
        let (status, message, body) = match body["name"].as_str()? {
            "priority: p2" => (422, "Validation Failed", Some(json!({
                "message": "Validation Failed",
                "errors": [{ "resource": "Label", "code": "already_exists", "field": "name" }]
            }).to_string())),
            "priority: p3" => (500, "Internal Server Error", None),
            _ => return None,
        };
        Some(Err(ForemandError::GitHub(GitHubError::Api {
            status,
            message: message.into(),
            body,
        })))
    }));

    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(FixedClock::new(now_unix)))
        .with_tracker_write(mock.clone())
        .start()
        .await
        .unwrap();

    let sock = founder_sock.clone();
    assert!(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "repo.init",
                json!({ "repo": "acme/app", "default_branch": "-bad-ref", "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .is_err()
    );
    assert!(mock.calls().is_empty());

    let core = daemon.core();
    core.store
        .upsert_repo(make_repo("acme/registered"))
        .await
        .unwrap();
    for (repo, registered) in [("acme/app", false), ("acme/registered", true)] {
        let partial: RepoInitResult =
            rpc_ok_typed(&founder_sock, "repo.init", json!({ "repo": repo })).await;
        assert_eq!(partial.action, RepoInitAction::Failed, "{repo}");
        assert_eq!(partial.registered, registered, "{repo}");
        assert!(
            partial
                .labels
                .iter()
                .any(|l| l.name == "priority: p2" && l.status == RepoInitLabelStatus::Present)
        );
        assert!(
            partial
                .labels
                .iter()
                .any(|l| l.name == "priority: p3" && l.status == RepoInitLabelStatus::Failed)
        );
    }
    assert!(
        mock.calls()
            .iter()
            .filter(|call| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("labels(first: 100")))
            .count()
            >= 3
    );

    core.set_relation_completeness("acme/app", RelationCompleteness::complete());
    core.store
        .register_repo(RepoRegistration {
            repo: "acme/app".into(),
            checkout_path: None,
            default_branch: Some("main".into()),
            default_sha: Some(sha.clone()),
            config_yaml: Some(
                "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n"
                    .into(),
            ),
            config_sha: Some(sha.clone()),
        })
        .await
        .unwrap();

    let q_body = "## Goal\nPrereq.\n\n## Done when\n- [ ] Done.\n\n## Out of scope\nNone.\n\n\
                  ## Choices made\n### Decision needed, 2026-12-12 (Q1; coordinator)\nPick one?\n";
    for rec in [
        IssueRecord {
            repo: "acme/app".into(),
            number: 1,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Parked armed task".into(),
            body: ready_body(1, &sha, &refreshed),
            labels: vec!["area: core".into(), "priority: p1".into(), "spec: ready".into()],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
        IssueRecord {
            repo: "acme/app".into(),
            number: 10,
            state: "open".into(),
            issue_type: Some("Epic".into()),
            title: "Goal epic".into(),
            body: "## Goal\nEpic.\n\n## Done when\n- [ ] Done.\n\n## Out of scope\nNone.\n\n## Choices made\nNone.\n".into(),
            labels: vec!["area: core".into(), "priority: p1".into()],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
        IssueRecord {
            repo: "acme/app".into(),
            number: 11,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Child task".into(),
            body: ready_body(11, &sha, &refreshed),
            labels: vec!["area: core".into(), "priority: p1".into(), "spec: ready".into()],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
        IssueRecord {
            repo: "acme/app".into(),
            number: 12,
            state: "open".into(),
            issue_type: Some("Task".into()),
            title: "Transitive blocker".into(),
            body: q_body.into(),
            labels: vec![
                "area: core".into(),
                "priority: p1".into(),
                "spec: draft".into(),
                "needs: decision".into(),
            ],
            milestone: Some("v1".into()),
            updated_at: now_unix,
            foreman_block_json: None,
        },
    ] {
        core.store.upsert_issue(rec).await.unwrap();
    }
    core.store
        .replace_issue_relations(
            "acme/app",
            vec![
                IssueRelation {
                    parent_or_blocked: 10,
                    child_or_blocker: 11,
                    kind: IssueRelationKind::SubIssue,
                },
                IssueRelation {
                    parent_or_blocked: 11,
                    child_or_blocker: 12,
                    kind: IssueRelationKind::BlockedBy,
                },
            ],
        )
        .await
        .unwrap();

    core.store
        .insert_lane(LaneRecord {
            attempt_id: Uuid::new_v4().to_string(),
            repo: "acme/app".into(),
            issue: 1,
            attempt_num: 1,
            state: LaneState::ParkedArmed,
            route: "primary".into(),
            account: LaneAccount::Primary,
            skill: None,
            role_selection: None,
            pid: None,
            start_time_ns: None,
            thread_id: None,
            workspace_path: None,
            port_base: None,
            capability_id: None,
            token_sha256: None,
            token_exp_unix: None,
            pr_number: None,
            exit_cause: None,
            started_at: now_unix - 7 * 86_400,
            ended_at: None,
            retirement: None,
            spawn_attempted: true,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();

    let sock = founder_sock.clone();
    let st_res: RepoStateResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "repo.state", json!({ "repo": "acme/app" }))
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_res.issues.iter().find(|i| i.number == 1).unwrap().state,
        IssueDerivedState::Ready
    );

    let sock = founder_sock.clone();
    let act: ActivityReportResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "activity.report",
                json!({ "repo": "acme/app", "since": format_rfc3339_utc(now_unix - 60) }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(act.total_lanes.parked_armed, 1);

    let sock = founder_sock.clone();
    assert!(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "activity.report", json!({ "limit": 0 }))
        })
        .await
        .unwrap()
        .is_err()
    );
    let sock = founder_sock.clone();
    assert!(
        tokio::task::spawn_blocking(move || {
            call_rpc(&sock, "activity.report", json!({ "since": "2026-02-30" }))
        })
        .await
        .unwrap()
        .is_err()
    );

    let sock = founder_sock.clone();
    let ho: HandoverResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "handover.generate",
                json!({ "repo": "acme/app", "goal": { "version": 1, "select": { "under": 10 } } }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert!(
        ho.open_questions
            .iter()
            .any(|q| q.issue == 12 && q.owner == QuestionOwner::Coordinator)
    );
    assert!(!ho.active_lanes.iter().any(|l| l.issue == 1));

    let sock = founder_sock.clone();
    let sync_mp: ProjectSyncResult = serde_json::from_value(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "project.sync",
                json!({ "repo": "acme/app", "project": 7, "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    assert!(
        sync_mp
            .entries
            .iter()
            .any(|e| e.issue == 1 && e.status == Some(ProjectBoardStatus::Ready))
    );

    mock.state().project.paging = Some(MockProjectPaging::Stalled);
    let sock = founder_sock.clone();
    assert!(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "project.sync",
                json!({ "repo": "acme/app", "project": 7, "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .is_err()
    );

    mock.state().project.paging = Some(MockProjectPaging::Unbounded);
    let sock = founder_sock.clone();
    assert!(
        tokio::task::spawn_blocking(move || {
            call_rpc(
                &sock,
                "project.sync",
                json!({ "repo": "acme/app", "project": 7, "dry_run": true }),
            )
        })
        .await
        .unwrap()
        .is_err()
    );

    daemon.shutdown().await.unwrap();
}
