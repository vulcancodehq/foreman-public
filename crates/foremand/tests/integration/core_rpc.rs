use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::DateTime;
use foreman_contract::config::parse_config;
use foreman_contract::goal::goal_under;
use foreman_contract::pr_attention::OwnerLaneState;
use foreman_contract::schema::validate_command_result;
use foreman_contract::snapshot::{BaseComparison, ComparisonStatus, MainCommit, SnapshotCheck};
use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid_with;
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, ERR_INVALID_REQUEST, ERR_UNSUPPORTED_VERSION,
    FrameReader, HarnessKind, IssueRelationKind, LaneAccount, LaneExitOutcome, LaneState,
    MAX_CONTROL_FRAME_BYTES, MergeableLocal, NoticeKind, PressureLevel, RpcError, RpcPayload,
    RpcRequest, RpcResponse, SocketEndpoint, WatchEvent, sha256_hex, sign_capability,
    write_json_frame,
};
use foreman_runtime::{BoxFuture, StaticPressureProbe};
use foreman_store::lanes::LaneReservation;
use foreman_store::test_support::{make_issue, make_pull, make_relation, make_repo, starting_lane};
use foreman_store::{
    GLOBAL_EVENT_REPO, IssueRecord, LaneRecord, LaneRetirement, LaneRoleSelection, LaneTransition,
    LateConflictDisarmPhase, LateConflictDisarmRecord, NoticeRecord, PrFilesUpdate, PullRecord,
    RepoRecord, SchemaProfile, Store, StoreConfig, StoredCommitCheck, StoredMainHealthCommit,
};
use foreman_test_support::{
    AtomicClock, ChildGuard, HANG_GUARD, SwitchPeerAuth, rpc_call as rpc, rpc_ok, wait_until_async,
};
use foremand::test_support::{
    MockPull, MockTrackerClient, RecordedCall, WhClient, complete_repo_catalog, seed_repo_catalog,
    test_daemon_config,
};
use foremand::{
    BrokerClient, BrokerPingResult, Clock, DaemonConfig, DeltaCheckRun, DeltaFetchOutcome,
    DeltaIssue, DeltaPull, ERR_INVALID_PARAMS, ERR_NOT_FOUND, ERR_NOT_IMPLEMENTED, ERR_UNKNOWN_OP,
    ForemandBuilder, ForemandDaemon, ForemandError, ForemandResult, FounderPeerPolicy,
    HydratedRelations, InMemoryBrokerClient, LaneIdentityPolicy, MintLaneCapRequest,
    MintedLaneCapability, PeerAuthenticator, PeerCredentials, PersistedWatchEvent, PrAttentionRows,
    RegisterRepoInput, RelationCompleteness, RepoPlanInput, SidecarEndpoints, TrackerDeltaClient,
    UidGidIdentity, compute_pr_attention, compute_repo_plan,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, oneshot};
use uuid::Uuid;

const CFG_YAML: &str = "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 3\n  max_running: 3\n";
const EPIC_BODY: &str = "## Goal\nShip\n\n## Done when\n- [ ] Ok\n\n## Out of scope\nNone\n\n## Choices made\nDefault\n";

fn agent_issue_body_with_base(base: &str, touches: &str) -> String {
    format!(
        "{EPIC_BODY}\n## Foreman\n```yaml\nlane:\n  base: {base}\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [{touches}]\n```\n"
    )
}

fn agent_issue_body(touches: &str) -> String {
    agent_issue_body_with_base(&"a".repeat(40), touches)
}

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

fn no_sidecars(d: &Path) -> SidecarEndpoints {
    let p = |f: &str| d.join(f);
    SidecarEndpoints {
        broker: p("b.sock"),
        relay: p("r.sock"),
        reviewer: p("rv.sock"),
        qa_lane: p("ql.sock"),
        qa_founder: p("qf.sock"),
        diag: p("d.sock"),
    }
}

async fn start_core_daemon(dir: &Path, clock: Arc<AtomicClock>) -> ForemandDaemon {
    ForemandBuilder::new(DaemonConfig::in_dir(dir))
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock as Arc<dyn Clock>)
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_sidecar_endpoints(no_sidecars(dir))
        .start()
        .await
        .unwrap()
}

fn control_issue() -> IssueRecord {
    IssueRecord {
        title: "Control".into(),
        body: String::new(),
        issue_type: None,
        labels: Vec::new(),
        milestone: None,
        foreman_block_json: None,
        updated_at: 1_700_000_000,
        ..make_issue("acme/app", 99, "open")
    }
}

fn issue_rec(num: u64, kind: &str, ready: bool, touches: Option<&str>) -> IssueRecord {
    let mut labels = vec!["area: core".into(), "priority: p1".into()];
    if ready {
        labels.push("spec: ready".into());
    }
    IssueRecord {
        body: touches
            .map(agent_issue_body)
            .unwrap_or_else(|| EPIC_BODY.into()),
        issue_type: Some(kind.into()),
        labels,
        milestone: Some("v1".into()),
        foreman_block_json: None,
        updated_at: 1_700_000_000,
        ..make_issue("acme/app", num, "open")
    }
}

async fn seed_green_main(store: &Store) {
    store
        .replace_main_health_commits(
            "acme/app",
            vec![StoredMainHealthCommit {
                oid: "a".repeat(40),
                checks: vec![StoredCommitCheck {
                    name: "CI".to_owned(),
                    state: "success".to_owned(),
                    ..StoredCommitCheck::default()
                }],
            }],
        )
        .await
        .unwrap();
}

fn notice_ev(repo: &str, idx: i64) -> WatchEvent {
    WatchEvent::NoticeEmitted {
        repo: repo.to_owned(),
        notice_id: format!("n-{idx}"),
        kind: NoticeKind::Info,
        message: format!("msg {idx}"),
        ts_unix: 2_000 + idx,
    }
}

#[tokio::test]
async fn fresh_state_dir_boot_keeps_shared_ancestors_traversable_and_control_private() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("xdg-state/foreman");
    let mut cfg = DaemonConfig::in_dir(&state);
    cfg.broker_socket_path = tmp.path().join("missing-broker.sock");

    let h = ForemandBuilder::new(cfg.clone())
        .without_lifecycle()
        .start()
        .await
        .unwrap();
    for p in [
        tmp.path().join("xdg-state"),
        state,
        cfg.workspaces_root.clone(),
        cfg.trash_root.clone(),
    ] {
        assert_eq!(mode(&p), 0o755, "{}", p.display());
    }
    assert_eq!(mode(&cfg.mirrors_root), 0o700);
    assert_eq!(mode(cfg.db_path.parent().unwrap()), 0o700);
    assert_eq!(mode(&cfg.db_path), 0o600);
    assert_eq!(mode(&cfg.socket_path), 0o600);
    h.shutdown().await.unwrap();

    let existing = tmp.path().join("existing-foreman");
    fs::create_dir(&existing).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg2 = DaemonConfig::in_dir(&existing);
    cfg2.ensure_directories().unwrap();
    assert_eq!(mode(&existing), 0o755);
    assert_eq!(mode(cfg2.db_path.parent().unwrap()), 0o700);
}

#[tokio::test]
async fn missing_broker_socket_retains_pending_revocations_until_real_unix_broker_starts() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    let broker_sock = tmp.path().join("broker.sock");
    cfg.broker_socket_path = broker_sock.clone();
    cfg.revocation_retry_interval = Duration::from_millis(20);

    let cap_id = Uuid::new_v4();
    cfg.ensure_directories().unwrap();
    {
        let pre_store = Store::open_with_config(
            &cfg.db_path,
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )
        .unwrap();
        pre_store
            .enqueue_pending_revocation(&cap_id.to_string(), 20_000)
            .await
            .unwrap();
        pre_store.shutdown().await.unwrap();
    }

    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_clock(Arc::new(AtomicClock::new(10_000)))
        .start()
        .await
        .unwrap();

    assert_eq!(
        h.core().pending_revocations().await.unwrap()[0].cap_id,
        cap_id
    );
    let reg = rpc(
        h.socket_path(),
        "repo.register",
        json!({ "repo": "acme/app", "config_yaml": CFG_YAML }),
    )
    .await;
    assert!(reg.is_ok());

    let off = rpc(h.socket_path(), "bootstrap", json!({ "repo": "acme/app" })).await;
    let v = off.result().unwrap();
    assert_eq!(v["broker"]["available"], json!(false));
    assert_eq!(v["broker"]["retryable"], json!(true));
    assert_eq!(v["sidecars"][0]["status"], json!("missing"));

    let spawn_mock_broker = |sock: &Path| {
        let _ = fs::remove_file(sock);
        let listener = UnixListener::bind(sock).unwrap();
        let (revoked_tx, revoked_rx) = mpsc::unbounded_channel::<Uuid>();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    acc = listener.accept() => {
                        let Ok((mut s, _)) = acc else { break };
                        let mut r = FrameReader::new();
                        let Ok(Some(req)) = r.read_json_frame::<RpcRequest, _>(&mut s, MAX_CONTROL_FRAME_BYTES).await else { continue };
                        let resp = match req.op().unwrap_or("") {
                            "broker.capability.revoke" => {
                                let id = Uuid::parse_str(req.params["cap_id"].as_str().unwrap()).unwrap();
                                let _ = revoked_tx.send(id);
                                RpcResponse::ok(req.id, json!({ "revoked": true }))
                            }
                            "broker.ping" => RpcResponse::ok(req.id, json!({ "status": "ok", "generation": 1, "role": "founder" })),
                            o => RpcResponse::err(req.id, RpcError::new("unknown_op", o)),
                        };
                        let _ = write_json_frame(&mut s, &resp, MAX_CONTROL_FRAME_BYTES).await;
                    }
                }
            }
        });
        (revoked_rx, stop_tx, task)
    };

    let drain_pending = || {
        wait_until_async(Duration::from_secs(2), || async {
            h.core()
                .pending_revocations()
                .await
                .unwrap()
                .is_empty()
                .then_some(())
        })
    };

    let (mut revoked_rx, stop_tx, task) = spawn_mock_broker(&broker_sock);
    let got = tokio::time::timeout(Duration::from_secs(5), revoked_rx.recv())
        .await
        .expect("background retry loop must drain pending revocation automatically")
        .unwrap();
    assert_eq!(got, cap_id);
    drain_pending().await.expect("pending revocations drained");

    let on = rpc(h.socket_path(), "bootstrap", json!({ "repo": "acme/app" })).await;
    let ov = on.result().unwrap();
    assert_eq!(ov["broker"]["available"], json!(true));
    assert_eq!(
        ov["broker"]["info"],
        json!({ "status": "ok", "generation": 1, "role": "founder", "workflow_claims_supported": false })
    );
    assert_eq!(ov["sidecars"][0]["status"], json!("reachable"));

    let _ = stop_tx.send(());
    let _ = task.await;
    let _ = fs::remove_file(&broker_sock);
    let cap2 = Uuid::new_v4();
    assert!(
        !h.core()
            .revoke_or_enqueue_capability(cap2, Some(20_000))
            .await
            .unwrap()
    );
    assert_eq!(
        h.core().pending_revocations().await.unwrap()[0].cap_id,
        cap2
    );

    let (mut revoked_rx2, stop_tx2, task2) = spawn_mock_broker(&broker_sock);
    let got2 = tokio::time::timeout(Duration::from_secs(5), revoked_rx2.recv())
        .await
        .expect("background retry loop must drain revocations enqueued during outage")
        .unwrap();
    assert_eq!(got2, cap2);
    drain_pending().await.expect("pending revocations drained");

    let _ = stop_tx2.send(());
    let _ = task2.await;
    let _ = fs::remove_file(&broker_sock);
    h.core()
        .store
        .write_tx(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fail_pending_revocations BEFORE INSERT ON pending_revocations
                 BEGIN SELECT RAISE(ABORT, 'simulated ENOSPC'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let cap3 = Uuid::new_v4();
    let persist_err = h
        .core()
        .revoke_or_enqueue_capability(cap3, Some(20_000))
        .await;
    assert!(
        persist_err.is_err(),
        "expected storage failure to propagate"
    );
    assert_eq!(
        h.core().pending_revocations().await.unwrap()[0].cap_id,
        cap3
    );

    let (mut revoked_rx3, stop_tx3, task3) = spawn_mock_broker(&broker_sock);
    let got3 = tokio::time::timeout(Duration::from_secs(5), revoked_rx3.recv())
        .await
        .expect("background retry loop must revoke in-memory fallback capability")
        .unwrap();
    assert_eq!(got3, cap3);
    h.core()
        .store
        .write_tx(|tx| {
            tx.execute_batch("DROP TRIGGER fail_pending_revocations;")?;
            Ok(())
        })
        .await
        .unwrap();
    drain_pending().await.expect("pending revocations drained");

    let _ = stop_tx3.send(());
    let _ = task3.await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn founder_rpc_covers_core_ops_planning_reconcile_notices_and_error_codes() {
    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(AtomicClock::new(1_700_000_000));
    let tracker = Arc::new(MockTrackerClient::new(1));
    let sidecars = no_sidecars(tmp.path());
    let h = ForemandBuilder::new(DaemonConfig::in_dir(tmp.path()))
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock.clone())
        .with_tracker_write(tracker.clone())
        .with_sidecar_endpoints(sidecars.clone())
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();

    clock.advance(42);
    assert_eq!(
        rpc(sock, "ping", json!({})).await.result().unwrap()["uptime_secs"],
        json!(42)
    );
    let checkout = tmp.path().join("repo-checkout");
    fs::create_dir(&checkout).unwrap();
    let reg = rpc(
        sock,
        "repo.register",
        json!({
            "repo": "Acme/App",
            "checkout_path": checkout,
            "default_branch": "trunk",
            "default_sha": "a".repeat(40),
            "config_yaml": CFG_YAML,
        }),
    )
    .await;
    assert_eq!(reg.result().unwrap()["repo"]["repo"], json!("acme/app"));
    assert_eq!(
        reg.result().unwrap()["repo"]["default_branch"],
        json!("trunk")
    );
    seed_repo_catalog(h.core(), "acme/app", "trunk", Some(CFG_YAML));

    let store = &h.core().store;
    store
        .update_repo_etags(
            "acme/app",
            Some("\"etag-i\"".into()),
            Some("\"etag-p\"".into()),
            1_700_000_050,
        )
        .await
        .unwrap();
    let rereg = rpc(
        sock,
        "repo.register",
        json!({ "repo": "acme/app", "config_sha": "d".repeat(40) }),
    )
    .await;
    let rereg_repo = &rereg.result().unwrap()["repo"];
    assert_eq!(rereg_repo["default_branch"], json!("trunk"));
    assert_eq!(rereg_repo["checkout_path"], json!(checkout));
    assert_eq!(rereg_repo["etag_issues"], json!("\"etag-i\""));
    assert_eq!(rereg_repo["etag_pulls"], json!("\"etag-p\""));
    assert_eq!(rereg_repo["last_sync_at"], json!(1_700_000_050));
    assert_eq!(rereg_repo["config_sha"], json!("d".repeat(40)));

    store.upsert_issue(control_issue()).await.unwrap();
    for (n, k, r, t) in [
        (1, "Epic", false, None),
        (2, "Feature", true, Some("src/lib.rs")),
        (3, "Feature", true, Some("src/lane.rs")),
        (4, "Feature", true, Some("src/ready.rs")),
    ] {
        store.upsert_issue(issue_rec(n, k, r, t)).await.unwrap();
    }
    let rels = [2, 3, 4]
        .into_iter()
        .map(|c| make_relation(1, c, IssueRelationKind::SubIssue))
        .collect();
    store
        .replace_issue_relations("acme/app", rels)
        .await
        .unwrap();
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    for (pr, sha, file) in [
        (10, "b".repeat(40), "src/lib.rs"),
        (12, "e".repeat(40), "src/unlinked.rs"),
    ] {
        store
            .set_pr_files(PrFilesUpdate {
                repo: "acme/app",
                pr_number: pr,
                head_sha: &sha,
                files: vec![file.to_owned()],
                updated_at: 1_700_000_000,
            })
            .await
            .unwrap();
    }
    seed_green_main(store).await;

    let p10 = PullRecord {
        state: "OPEN".into(),
        branch: "feat/10-pr".into(),
        closing_issues: vec![2],
        auto_merge: true,
        checks_json: r#"[{"name":"CI","state":"failure"}]"#.into(),
        reviews_json:
            r#"[{"author":"alice","state":"changes_requested","submitted_at":1700000010}]"#.into(),
        mergeable_local: MergeableLocal::Conflicting,
        conflicting_files: Some(vec!["src/lib.rs".into()]),
        ..make_pull("acme/app", 10, &"b".repeat(40), &"a".repeat(40))
    };
    let p11 = PullRecord {
        number: 11,
        state: "merged".into(),
        branch: "feat/11-pr".into(),
        head_sha: "c".repeat(40),
        closing_issues: vec![3],
        checks_json: "[]".into(),
        reviews_json: "[]".into(),
        mergeable_local: MergeableLocal::Clean,
        conflicting_files: None,
        ..p10.clone()
    };
    let p12 = PullRecord {
        number: 12,
        state: "open".into(),
        branch: "chore/unlinked".into(),
        head_sha: "e".repeat(40),
        closing_issues: vec![],
        checks_json: r#"[{"name":"CI","state":"failure"}]"#.into(),
        reviews_json: "[]".into(),
        mergeable_local: MergeableLocal::Clean,
        conflicting_files: None,
        ..p10.clone()
    };
    store.upsert_pull(p10).await.unwrap();
    store.upsert_pull(p11).await.unwrap();
    store.upsert_pull(p12).await.unwrap();

    let res = LaneReservation {
        attempt_id: Uuid::new_v4().to_string(),
        issue: 3,
        route: "default".to_owned(),
        account: LaneAccount::Primary,
        role: None,
        skill: None,
        role_selection: None,
        workspace_path: None,
        capability_id: None,
        started_at: 1_700_000_000,
        workflow_grants: Vec::new(),
    };
    let rows = store
        .reserve_lanes_atomic("acme/app", vec![res])
        .await
        .unwrap()
        .unwrap();
    let lane3_id = rows[0].attempt_id.clone();
    store
        .transition_lane(
            &lane3_id,
            LaneTransition::Running {
                pid: Some(9999),
                start_time_ns: Some(1),
                thread_id: None,
            },
        )
        .await
        .unwrap();
    store
        .transition_lane(
            &lane3_id,
            LaneTransition::ParkedArmed {
                pr_number: Some(11),
            },
        )
        .await
        .unwrap();
    store
        .transition_lane(
            &lane3_id,
            LaneTransition::Resuming {
                pid: Some(10000),
                start_time_ns: Some(2),
                thread_id: None,
            },
        )
        .await
        .unwrap();

    let dry_p = json!({ "repo": "acme/app", "kind": "action_required", "message": "Preview", "issue": 2, "dry_run": true });
    assert_eq!(
        rpc(sock, "notify", dry_p).await.result().unwrap()["dry_run"],
        json!(true)
    );
    assert!(
        store
            .list_notices(Some("acme/app"), false)
            .await
            .unwrap()
            .is_empty()
    );

    let live_p =
        json!({ "repo": "acme/app", "kind": "action_required", "message": "Approve", "issue": 2 });
    assert_eq!(
        rpc(sock, "notify", live_p).await.result().unwrap()["dry_run"],
        json!(false)
    );

    let scope = json!({ "repo": "acme/app", "goal": { "version": 1, "select": { "under": 1 } }, "today": "2026-12-10" });
    let plan_resp = rpc(sock, "plan", scope.clone()).await;
    let pv = plan_resp.result().unwrap();
    assert_eq!(pv["repo"], json!("acme/app"));
    assert_eq!(pv["has_invalid"], json!(false));
    let ready_nums: Vec<u64> = pv["plan"]["ready"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["number"].as_u64())
        .collect();
    let running_issues: Vec<u64> = pv["plan"]["running"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["issue"].as_u64())
        .collect();
    assert_eq!(ready_nums, vec![4]);
    assert_eq!(pv["plan"]["batch"], json!([4]));
    assert!(running_issues.contains(&3), "running={running_issues:?}");
    assert!(
        pv["pr_attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["pr"] == json!(10) && a["reason"] == json!("conflicting")),
        "expected conflicting attention on PR #10: {}",
        pv["pr_attention"]
    );

    let boot = rpc(sock, "bootstrap", scope.clone()).await;
    let bv = boot.result().unwrap();
    assert_eq!(bv["scoped_descendants"], json!([2, 3, 4]));
    assert_eq!(bv["status"]["open_pulls"], json!(2));
    assert_eq!(bv["notices"].as_array().unwrap().len(), 1);
    assert_eq!(bv["sidecars"].as_array().unwrap().len(), 6);
    assert_eq!(bv["broker"]["available"], json!(true));
    validate_command_result("bootstrap", bv).unwrap();
    assert!(bv["plan"]["scope"].get("goal").is_some());
    assert!(bv["plan"]["goal"].get("goal").is_some());

    let st = rpc(sock, "status", json!({ "repo": "acme/app" })).await;
    let st = st.result().unwrap();
    assert_eq!(st["lanes"].as_array().unwrap().len(), 1);
    assert_eq!(
        st["lane_path"],
        json!("/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin")
    );
    assert_eq!(st["harness_commands"], json!({}));

    for root in [99, 404] {
        let rec = rpc(
            sock,
            "reconcile",
            json!({
                "repo": "acme/app", "goal": {"version": 1, "select": {"under": root}}
            }),
        )
        .await;
        assert_eq!(
            rec.error().map(|e| e.code.as_str()),
            Some(ERR_INVALID_PARAMS),
            "root {root}"
        );
    }
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::default());
    let under = goal_under(&[1]).unwrap();
    assert!(matches!(
        h.core().reconcile("acme/app", Some(&under)).await,
        Err(foremand::ForemandError::Plan(_))
    ));
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());

    let notice_guides = [
        (
            "info",
            "references/playbook-running-lane-notices.md#running-lane-notices",
        ),
        (
            "warning",
            "references/playbook-running-lane-notices.md#running-lane-notices",
        ),
        (
            "action_required",
            "references/durable-writes-founder-notification.md#founder-notification",
        ),
        (
            "stall",
            "references/playbook-stuck-lane-ladder.md#stuck-lane-ladder",
        ),
        (
            "health",
            "references/event-health-changed.md#health_changed",
        ),
        (
            "release",
            "references/event-health-changed.md#health_changed",
        ),
        (
            "rate_limit",
            "references/event-rate-limit-alert.md#rate_limit_alert",
        ),
    ];
    for (kind, _) in notice_guides {
        if kind != "action_required" {
            let result = rpc(
                sock,
                "notify",
                json!({ "repo": "acme/app", "kind": kind, "message": kind, "issue": 2 }),
            )
            .await;
            assert!(result.is_ok(), "{kind}: {:?}", result.error());
        }
    }

    let rec = rpc(
        sock,
        "reconcile",
        json!({ "repo": "acme/app", "goal": { "version": 1, "select": { "under": 1 } } }),
    )
    .await;
    let result = rec.result().unwrap();
    let acts = result["actions"].as_array().unwrap();
    let stuck_lane = "references/playbook-stuck-lane-ladder.md#stuck-lane-ladder";
    for (kind, guide, command) in [
        (
            "wake_conflict",
            stuck_lane,
            Some("foreman resume acme/app 2 --reason conflict --dry-run --json"),
        ),
        (
            "wake_check_failed",
            stuck_lane,
            Some("foreman resume acme/app 2 --reason check_failed --dry-run --json"),
        ),
        (
            "wake_review_changes_requested",
            stuck_lane,
            Some("foreman resume acme/app 2 --reason review_changes_requested --dry-run --json"),
        ),
        (
            "verify_merged_pr",
            "references/post-merge-checks.md#post-merge-checks",
            Some("foreman verify acme/app --json"),
        ),
        ("inspect_stalled_lane", stuck_lane, None),
    ] {
        let action = acts
            .iter()
            .find(|a| a["action"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} in {acts:?}"));
        assert_eq!(action["guide"], guide, "{kind}");
        assert_eq!(
            action.get("command"),
            command.map(serde_json::Value::from).as_ref(),
            "{kind}"
        );
    }
    for (kind, guide) in notice_guides {
        let action = acts
            .iter()
            .find(|a| a["action"] == "review_notice" && a["kind"] == kind)
            .unwrap_or_else(|| panic!("missing notice {kind} in {acts:?}"));
        assert_eq!(action["guide"], guide, "{kind}");
        assert!(action.get("command").is_none(), "{kind}");
    }
    assert!(!acts.iter().any(|a| a["pr_number"] == json!(12)));
    validate_command_result("v2-reconcile", result).unwrap();

    let expiry = foreman_store::format_rfc3339_utc(clock.now_unix() + 3_600);
    rpc_ok(
        sock,
        "authority.role.set",
        json!({"scope": "acme", "role": "routine", "expires_at": expiry}),
    )
    .await;
    let authority = rpc_ok(sock, "authority.show", json!({"repo": "acme/app"})).await;
    let readiness = rpc_ok(
        sock,
        "authority.readiness",
        json!({"repo": "acme/app", "profile": "routine", "subjects": [2, 3, 4]}),
    )
    .await;
    let _listeners: Vec<_> = [
        sidecars.broker,
        sidecars.relay,
        sidecars.reviewer,
        sidecars.qa_lane,
        sidecars.qa_founder,
    ]
    .into_iter()
    .map(|path| UnixListener::bind(path).unwrap())
    .collect();
    let calls_before = tracker.calls().len();
    let startup = rpc_ok(sock, "bootstrap.startup", scope.clone()).await;
    assert_eq!(tracker.calls().len(), calls_before);
    validate_command_result("bootstrap-startup", &startup).unwrap();
    let mut expected_plan = bv["plan"].clone();
    for section in ["goal", "scope"] {
        expected_plan[section]
            .as_object_mut()
            .unwrap()
            .remove("goal");
    }
    assert_eq!(startup["plan"], expected_plan);
    assert_eq!(startup["broker"], "available");
    assert_eq!(startup["sidecars"], json!([bv["sidecars"][5]]));
    assert_eq!(
        startup["authority"],
        json!({
            "revision": authority["revision"], "roles": authority["roles"], "grants": authority["grants"],
        })
    );
    assert_eq!(startup["readiness"]["ready"], readiness["ready"]);
    assert_eq!(
        startup["readiness"]["policy_revision"],
        readiness["policy_revision"]
    );
    assert_eq!(
        startup["readiness"]["covering_grants"],
        json!(["role:acme"])
    );
    let uncovered = startup["readiness"]["uncovered"].as_array().unwrap();
    assert_eq!(uncovered.len(), 3);
    for (row, subject) in uncovered.iter().zip([2, 3, 4]) {
        assert_eq!(row["action"], "design-approval");
        assert_eq!(row["subject"], subject);
        assert!(!row["reasons"].as_array().unwrap().is_empty());
    }
    assert_eq!(
        startup["actions"],
        startup_actions(result["actions"].clone())
    );
    for action in acts
        .iter()
        .filter(|action| action["action"] == "review_notice")
    {
        assert!(startup["notices"].as_array().unwrap().iter().any(|notice| {
            notice["notice_id"] == action["notice_id"] && notice["message"] == action["message"]
        }));
    }
    let _diag = UnixListener::bind(sidecars.diag).unwrap();
    let healthy = rpc_ok(sock, "bootstrap.startup", scope).await;
    assert_eq!(healthy["sidecars"], "reachable");
    validate_command_result("bootstrap-startup", &healthy).unwrap();
    let missing = rpc(sock, "bootstrap.startup", json!({"repo": "acme/missing"})).await;
    let error = missing.error().unwrap();
    assert_eq!(error.code, ERR_NOT_FOUND);
    assert!(error.message.starts_with("bootstrap: "));

    let mut legacy_result = result.clone();
    for action in legacy_result["actions"].as_array_mut().unwrap() {
        let fields = action.as_object_mut().unwrap();
        fields.remove("guide");
        fields.remove("command");
    }
    validate_command_result("v2-reconcile", &legacy_result).unwrap();
    legacy_result["actions"][0]["unexpected"] = json!(true);
    assert!(validate_command_result("v2-reconcile", &legacy_result).is_err());

    let unscoped = rpc(sock, "reconcile", json!({ "repo": "acme/app" })).await;
    let unlinked = unscoped.result().unwrap()["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "wake_check_failed" && a["pr_number"] == 12)
        .expect("unlinked PR with a failed check");
    assert_eq!(unlinked["guide"], stuck_lane);
    assert!(unlinked.get("command").is_none());

    let res2 = LaneReservation {
        attempt_id: Uuid::new_v4().to_string(),
        issue: 2,
        route: "default".to_owned(),
        account: LaneAccount::Primary,
        role: None,
        skill: None,
        role_selection: None,
        workspace_path: None,
        capability_id: None,
        started_at: 1_700_000_001,
        workflow_grants: Vec::new(),
    };
    let rows2 = store
        .reserve_lanes_atomic("acme/app", vec![res2])
        .await
        .unwrap()
        .unwrap();
    let tracked = HashSet::from([rows2[0].attempt_id.clone(), lane3_id.clone()]);
    let tracked_rec = h
        .core()
        .reconcile_with_tracked("acme/app", Some(&goal_under(&[1]).unwrap()), &tracked)
        .await
        .unwrap();
    assert!(!tracked_rec.actions.iter().any(|a| matches!(
        &a.action,
        foremand::ReconcileAction::WakeConflict { .. }
            | foremand::ReconcileAction::WakeCheckFailed { .. }
            | foremand::ReconcileAction::WakeReviewChangesRequested { .. }
            | foremand::ReconcileAction::InspectStalledLane { .. }
    )));

    store
        .upsert_issue(IssueRecord {
            state: "closed".into(),
            milestone: Some("v2".into()),
            ..issue_rec(3, "Feature", true, Some("src/lane.rs"))
        })
        .await
        .unwrap();
    store
        .replace_issue_relations(
            "acme/app",
            vec![
                make_relation(1, 3, IssueRelationKind::SubIssue),
                make_relation(1, 4, IssueRelationKind::SubIssue),
                make_relation(3, 2, IssueRelationKind::BlockedBy),
                make_relation(4, 2, IssueRelationKind::BlockedBy),
            ],
        )
        .await
        .unwrap();
    for (select, owes_verify, owes_wake) in [
        (json!({ "under": 1 }), true, true),
        (
            json!({ "all": [{"under": 1}, {"milestone": "v2"}] }),
            true,
            false,
        ),
        (json!({ "milestone": "v2" }), true, false),
        (json!({ "issue": 2 }), false, true),
    ] {
        let rec = rpc(
            sock,
            "reconcile",
            json!({ "repo": "acme/app", "goal": { "version": 1, "select": select } }),
        )
        .await;
        let startup = rpc_ok(
            sock,
            "bootstrap.startup",
            json!({ "repo": "acme/app", "goal": { "version": 1, "select": select } }),
        )
        .await;
        assert_eq!(
            startup["actions"],
            startup_actions(rec.result().unwrap()["actions"].clone())
        );
        let acts = rec.result().unwrap()["actions"].as_array().unwrap().clone();
        assert_eq!(
            acts.iter().any(|a| a["action"] == "verify_merged_pr"),
            owes_verify,
            "select={select} actions={acts:?}"
        );
        assert_eq!(
            acts.iter().any(|a| a["action"] == "wake_conflict"),
            owes_wake,
            "select={select} actions={acts:?}"
        );
    }

    let sym_checkout = tmp.path().join("checkout-link");
    symlink(&checkout, &sym_checkout).unwrap();
    let r = "acme/app";
    let cases = [
        (
            "launch",
            json!({"repo": r, "issues": [2]}),
            ERR_NOT_IMPLEMENTED,
        ),
        ("resume", json!({"attempt_id": "a1"}), ERR_NOT_IMPLEMENTED),
        ("stop", json!({"attempt_id": "a1"}), ERR_NOT_IMPLEMENTED),
        ("verify", json!({"repo": r}), ERR_NOT_IMPLEMENTED),
        (
            "lane.park_armed",
            json!({"attempt_id": "a1", "pr_number": 10}),
            ERR_NOT_IMPLEMENTED,
        ),
        ("no.such.op", json!({}), ERR_UNKNOWN_OP),
        ("ping", json!({"unexpected": true}), ERR_INVALID_PARAMS),
        (
            "repo.register",
            json!({"unknown_field": true}),
            ERR_INVALID_PARAMS,
        ),
        (
            "repo.register",
            json!({"repo": r, "default_branch": "-bad"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "repo.register",
            json!({"repo": r, "default_sha": "not-a-sha"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "repo.register",
            json!({"repo": r, "checkout_path": "relative/path"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "repo.register",
            json!({"repo": r, "checkout_path": "/tmp/../etc"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "repo.register",
            json!({"repo": r, "checkout_path": sym_checkout}),
            ERR_INVALID_PARAMS,
        ),
        (
            "plan",
            json!({"repo": r, "today": "bad"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "plan",
            json!({"repo": r, "goal": {"version": 2, "select": {"issue": 2}}}),
            ERR_INVALID_PARAMS,
        ),
        (
            "notify",
            json!({"repo": "acme/missing", "kind": "info", "message": "hi"}),
            ERR_NOT_FOUND,
        ),
        (
            "notify",
            json!({"repo": r, "kind": "info", "message": "hi", "issue": 0}),
            ERR_INVALID_PARAMS,
        ),
        (
            "notify",
            json!({"repo": r, "kind": "info", "message": "hi", "pr": 0}),
            ERR_INVALID_PARAMS,
        ),
        ("status", json!({"repo": "acme/missing"}), ERR_NOT_FOUND),
    ];
    for (op, params, code) in cases {
        let resp = rpc(sock, op, params).await;
        assert_eq!(resp.error().unwrap().code, code, "op={op}");
    }

    let bad_ver_id = Uuid::new_v4();
    let bad_op_id = Uuid::new_v4();
    for (raw, expected_id, expected_code) in [
        (
            json!({"v": 99, "id": bad_ver_id, "op": "ping", "params": {}}),
            bad_ver_id,
            ERR_UNSUPPORTED_VERSION,
        ),
        (
            json!({"v": 1, "id": bad_op_id, "op": 123, "params": {}}),
            bad_op_id,
            ERR_INVALID_REQUEST,
        ),
    ] {
        let mut s = UnixStream::connect(sock).await.unwrap();
        write_json_frame(&mut s, &raw, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        let resp: RpcResponse = FrameReader::new()
            .read_json_frame(&mut s, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.id, expected_id);
        assert_eq!(resp.error().unwrap().code, expected_code);
    }
    h.shutdown().await.unwrap();
}

fn startup_actions(mut actions: serde_json::Value) -> serde_json::Value {
    for action in actions.as_array_mut().unwrap() {
        if action["action"] == "review_notice" {
            assert!(action.as_object_mut().unwrap().remove("message").is_some());
        }
    }
    actions
}

async fn subscribe(h: &ForemandDaemon, params: serde_json::Value) -> UnixStream {
    let mut sub = UnixStream::connect(h.socket_path()).await.unwrap();
    let req = RpcRequest::new("events.subscribe", params);
    write_json_frame(&mut sub, &req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    sub
}

async fn frame(sub: &mut UnixStream) -> RpcPayload {
    FrameReader::new()
        .read_json_frame::<RpcResponse, _>(sub, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap()
        .payload
}

async fn read_to_close(stream: &mut UnixStream) {
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(stream, &mut rest)
        .await
        .unwrap();
}

fn assert_deadline(start: tokio::time::Instant, expected: Duration) {
    // Tokio rounds the paused clock's deadline up to the next millisecond tick.
    let elapsed = start.elapsed();
    assert!(
        (expected..=expected + Duration::from_millis(1)).contains(&elapsed),
        "{elapsed:?} vs {expected:?}"
    );
}

#[tokio::test]
async fn events_batch_drains_replay_and_times_out_only_when_idle() {
    let tmp = TempDir::new().unwrap();
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(2000))).await;
    for params in [
        json!({"batch_window_ms":30001}),
        json!({"max_wait_secs":0}),
        json!({"max_wait_secs":3601}),
        json!({"batch_window_ms":-1}),
    ] {
        let response = rpc(h.socket_path(), "events.subscribe", params).await;
        assert_eq!(response.error().unwrap().code, ERR_INVALID_PARAMS);
    }
    for i in 1..=2 {
        h.core().emit_event(notice_ev("acme/app", i)).await.unwrap();
    }
    tokio::time::pause();
    for ms in [0, 250, 30000] {
        let mut sub = subscribe(&h, json!({"batch_window_ms":ms,"max_wait_secs":1})).await;
        for seq in 1..=2 {
            assert!(
                matches!(frame(&mut sub).await, RpcPayload::StreamChunk{result} if result["seq"] == seq)
            );
        }
        let start = tokio::time::Instant::now();
        assert!(
            matches!(frame(&mut sub).await, RpcPayload::StreamDone{result} if result == json!({"reason":"batch_complete","sent":2,"last_seq":2}))
        );
        assert_deadline(start, Duration::from_millis(ms));
    }
    let start = tokio::time::Instant::now();
    let idle = rpc(
        h.socket_path(),
        "events.subscribe",
        json!({"repo":"acme/other","batch_window_ms":0,"max_wait_secs":1}),
    )
    .await;
    assert!(
        matches!(idle.payload, RpcPayload::StreamDone{result} if result == json!({"reason":"heartbeat_timeout","sent":0,"last_seq":0}))
    );
    assert_deadline(start, Duration::from_secs(1));
    tokio::time::resume();
    h.shutdown().await.unwrap();
}

pub(super) type LogFields = serde_json::Map<String, serde_json::Value>;

/// Records the fields of each log event that `selects` accepts.
#[derive(Clone)]
pub(super) struct LogCapture {
    selects: fn(&tracing::Metadata<'_>) -> bool,
    events: Arc<std::sync::Mutex<Vec<LogFields>>>,
}

impl LogCapture {
    fn new(selects: fn(&tracing::Metadata<'_>) -> bool) -> Self {
        Self {
            selects,
            events: Arc::default(),
        }
    }

    /// While only one dispatcher exists, `tracing` disables a callsite for good if another thread
    /// reaches it first, so this keeps a second one alive.
    pub(super) fn install(&self) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
        (
            tracing::Dispatch::new(self.clone()),
            tracing::subscriber::set_default(self.clone()),
        )
    }

    pub(super) fn take(&self) -> Vec<LogFields> {
        std::mem::take(&mut self.events.lock().unwrap())
    }
}

impl tracing::Subscriber for LogCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        (self.selects)(metadata)
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(LogFields);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0
                    .insert(field.name().into(), format!("{value:?}").into());
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
            fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                self.0.insert(field.name().into(), value.into());
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.0.insert(field.name().into(), value.into());
            }
        }
        let mut fields = Fields(LogFields::new());
        event.record(&mut fields);
        self.events.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn replay_warns_about_an_unreadable_event_and_delivers_the_next() {
    let tmp = TempDir::new().unwrap();
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(2000))).await;
    for i in 1..=3 {
        h.core().emit_event(notice_ev("acme/app", i)).await.unwrap();
    }
    h.core()
        .store
        .write_tx(|tx| {
            tx.execute("UPDATE events SET payload_json = '{}' WHERE seq = 2", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let warnings = LogCapture::new(|metadata| *metadata.level() == tracing::Level::WARN);
    let logging = warnings.install();
    let mut sub = subscribe(&h, json!({"limit": 2})).await;
    for seq in [1, 3] {
        assert!(
            matches!(frame(&mut sub).await, RpcPayload::StreamChunk{result} if result["seq"] == seq)
        );
    }
    drop(logging);
    let logged = warnings.take();
    let skipped: Vec<_> = (logged.iter())
        .filter(|w| w.get("seq") == Some(&json!(2)))
        .collect();
    assert!(
        matches!(skipped.as_slice(), [warning] if warning.contains_key("error")),
        "{logged:?}"
    );
    h.shutdown().await.unwrap();
}

async fn start_planned_repo(dir: &Path, clock: Arc<AtomicClock>) -> ForemandDaemon {
    let h = start_core_daemon(dir, clock).await;
    let registration = json!({
        "repo": "Acme/App", "default_branch": "main", "default_sha": "a".repeat(40),
        "config_yaml": CFG_YAML,
    });
    rpc_ok(h.socket_path(), "repo.register", registration).await;
    seed_repo_catalog(h.core(), "acme/app", "main", Some(CFG_YAML));
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    let store = &h.core().store;
    store.upsert_issue(control_issue()).await.unwrap();
    seed_green_main(store).await;
    h
}

fn draft_issue(number: u64) -> IssueRecord {
    let mut draft = issue_rec(number, "Feature", false, None);
    draft.labels.push("spec: draft".into());
    draft
}

pub(super) fn admission_log() -> LogCapture {
    LogCapture::new(|metadata| metadata.target() == "foremand::admission")
}

pub(super) fn list(record: &LogFields, field: &str) -> serde_json::Value {
    serde_json::from_str(record[field].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn a_dated_refinement_query_keeps_live_drafts() {
    let tmp = TempDir::new().unwrap();
    let h = start_planned_repo(tmp.path(), AtomicClock::arc(1_797_000_000)).await;
    let sock = h.socket_path();
    let log = admission_log();
    let _logging = log.install();
    let live = json!({ "repo": "acme/app", "count": 2, "in_progress": [4, 7] });
    rpc_ok(sock, "refine.next", live).await;
    let dated = json!({ "repo": "acme/app", "count": 2, "today": "2026-12-29" });
    rpc_ok(sock, "refine.next", dated).await;
    rpc_ok(sock, "plan", json!({ "repo": "acme/app" })).await;
    let record = log.take().remove(0);
    assert_eq!(list(&record, "in_flight_refinements"), json!([4, 7]));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_idle_coordinator_backs_off_and_waits_for_quota_despite_unrelated_prs() {
    const NOW: i64 = 1_797_000_000;
    let tmp = TempDir::new().unwrap();
    let clock = AtomicClock::arc(NOW);
    let h = start_planned_repo(tmp.path(), clock.clone()).await;
    let (sock, store) = (h.socket_path(), &h.core().store);
    store.upsert_issue(draft_issue(4)).await.unwrap();
    store.upsert_issue(draft_issue(20)).await.unwrap();
    let unrelated = PullRecord {
        closing_issues: vec![20],
        ..make_pull("acme/app", 21, &"b".repeat(40), &"a".repeat(40))
    };
    store.upsert_pull(unrelated).await.unwrap();
    let log = admission_log();
    let _logging = log.install();
    let scope = json!({ "repo": "acme/app", "goal": { "version": 1, "select": { "issue": 4 } } });
    rpc_ok(sock, "plan", scope.clone()).await;
    let record = log.take().remove(0);
    assert_eq!(record["occupied_slots"], 1);
    assert_eq!(record["recommended_wait_secs"], 30);

    let wake = |since: i64| {
        json!({
            "repo": "acme/app", "since_seq": since, "max_wait_secs": 1, "batch_window_ms": 0
        })
    };
    tokio::time::pause();
    let since = h.core().latest_event_cursor().await.unwrap();
    for expected in [60, 120, 240, 300, 300] {
        let mut stream = subscribe(&h, wake(since)).await;
        read_to_close(&mut stream).await;
        assert_eq!(log.take()[0]["recommended_wait_secs"], expected);
    }
    let current = notice_ev("acme/app", NOW - 2_000);
    h.core().emit_event(current).await.unwrap();
    let mut stream = subscribe(&h, wake(since)).await;
    read_to_close(&mut stream).await;
    assert_eq!(log.take()[0]["recommended_wait_secs"], 30, "after an event");
    tokio::time::resume();

    let window = HashMap::from([("graphql".to_owned(), NOW + 700)]);
    store
        .reconcile_watch_state_with_events(
            GLOBAL_EVENT_REPO,
            NOW,
            move |_: Option<HashMap<String, i64>>| (window, Vec::new()),
        )
        .await
        .unwrap();
    for (at, expected) in [(0, 600), (600, 100), (699, 30), (700, 30)] {
        clock.set(NOW + at);
        rpc_ok(sock, "plan", scope.clone()).await;
        let wait = log.take()[0]["recommended_wait_secs"].clone();
        assert_eq!(wait, expected, "{at}s into the quota window");
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn refinement_passes_over_an_exhausted_revision_until_its_body_changes() {
    let tmp = TempDir::new().unwrap();
    let clock = AtomicClock::arc(1_797_000_000);
    let h = start_planned_repo(tmp.path(), clock.clone()).await;
    let (sock, store) = (h.socket_path(), &h.core().store);
    for number in [4, 7] {
        store.upsert_issue(draft_issue(number)).await.unwrap();
    }
    let selected = async |case: &str, expected: u64, candidates: serde_json::Value| {
        let params = json!({ "repo": "acme/app", "count": 1 });
        let answer = rpc_ok(sock, "refine.next", params).await;
        assert_eq!(answer["next"].as_array().unwrap().len(), 1, "{case}");
        assert_eq!(answer["next"][0]["issue"], expected, "{case}");
        assert_eq!(answer["candidates"], candidates, "{case}");
    };
    let exhaust = async |body: &str| {
        let key = format!("refine:4:{}", sha256_hex(body.as_bytes()));
        let alert = json!({ "repo": "Acme/App", "key": key, "message": "Three drafts failed" });
        let answer = rpc_ok(sock, "alert.record", alert).await;
        assert_eq!(answer["action"], "recorded");
    };
    selected("fresh", 4, json!([4, 7])).await;
    exhaust(EPIC_BODY).await;
    selected("idle", 7, json!([7])).await;

    let log = admission_log();
    let logging = log.install();
    let only_exhausted =
        json!({ "repo": "acme/app", "goal": { "version": 1, "select": { "issue": 4 } } });
    rpc_ok(sock, "plan", only_exhausted.clone()).await;
    let record = log.take().remove(0);
    assert_eq!(record["hold_reason"], "refinement exhausted");
    assert_eq!(record["recommended_wait_secs"], 600);
    let answer = rpc_ok(sock, "refine.next", only_exhausted).await;
    assert_eq!(
        (&answer["next"], &answer["complete"]),
        (&json!([]), &json!(true))
    );
    drop(logging);

    for number in [8, 9] {
        let ready = issue_rec(number, "Feature", true, Some("src/z.rs"));
        store.upsert_issue(ready).await.unwrap();
        let running = LaneRecord {
            state: LaneState::Running,
            ..starting_lane(&Uuid::new_v4().to_string(), "acme/app", number, 1)
        };
        store.insert_lane(running).await.unwrap();
    }
    selected("lanes running", 7, json!([7])).await;

    let body = format!("{EPIC_BODY}\nA new constraint.\n");
    let changed = IssueRecord {
        body: body.clone(),
        ..draft_issue(4)
    };
    store.upsert_issue(changed).await.unwrap();
    selected("body changed", 4, json!([4, 7])).await;
    exhaust(&body).await;
    selected("exhausted again", 7, json!([7])).await;
    clock.advance(30 * 86_400);
    selected("alert expired", 4, json!([4, 7])).await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn admission_evidence_explains_admitted_held_and_idle_plans() {
    let tmp = TempDir::new().unwrap();
    let h = start_planned_repo(tmp.path(), AtomicClock::arc(1_797_000_000)).await;
    let (sock, store) = (h.socket_path(), &h.core().store);

    let log = admission_log();
    let logging = log.install();
    let plan = json!({ "repo": "Acme/App" });
    let wake = json!({ "repo": "acme/app", "max_wait_secs": 1 });
    let one = |context: &str, mut records: Vec<LogFields>| {
        assert_eq!(records.len(), 1, "{context}: {records:?}");
        records.remove(0)
    };

    tokio::time::pause();
    rpc(sock, "events.subscribe", wake.clone()).await;
    assert_eq!(log.take(), [], "no goal has been planned");
    tokio::time::resume();

    let draft = draft_issue(4);
    let ready = issue_rec(5, "Feature", true, Some("src/a.rs"));
    let conflicting = issue_rec(6, "Feature", true, Some("src/a.rs"));
    let cases = [
        ("idle", None, json!([]), json!([]), "no eligible work"),
        (
            "unrefined",
            Some(draft),
            json!([4]),
            json!([]),
            "awaiting refinement",
        ),
        ("admitted", Some(ready), json!([4, 5]), json!([5]), "none"),
        (
            "held",
            Some(conflicting),
            json!([4, 5, 6]),
            json!([5]),
            "#5",
        ),
    ];
    for (name, issue, eligible, batch, hold) in cases {
        if let Some(issue) = issue {
            store.upsert_issue(issue).await.unwrap();
        }
        for op in ["plan", "bootstrap", "events.subscribe"] {
            let params = if op == "events.subscribe" {
                tokio::time::pause();
                wake.clone()
            } else {
                plan.clone()
            };
            let mut stream = UnixStream::connect(sock).await.unwrap();
            write_json_frame(
                &mut stream,
                &RpcRequest::new(op, params),
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .unwrap();
            frame(&mut stream).await;
            if op == "events.subscribe" {
                read_to_close(&mut stream).await;
                tokio::time::resume();
            }
            let record = one(&format!("{name} {op}"), log.take());
            let trigger = if op == "events.subscribe" {
                "events_wake"
            } else {
                op
            };
            assert_eq!(record["trigger"], trigger, "{name}");
            assert_eq!(record["session"], "acme/app", "{name}");
            assert_eq!(record["occupied_slots"], 0, "{name}");
            assert_eq!(list(&record, "admitted_batch"), batch, "{name} {op}");
            assert_eq!(list(&record, "in_flight_refinements"), json!([]), "{name}");
            let revisions = list(&record, "eligible_issue_revisions");
            let numbers: Vec<_> = (revisions.as_array().unwrap().iter())
                .map(|entry| entry["issue"].clone())
                .collect();
            assert_eq!(json!(numbers), eligible, "{name} {op}");
            let reason = record["hold_reason"].as_str().unwrap();
            assert!(reason.contains(hold), "{name} {op}: {reason}");
        }
    }

    let goal = json!({ "version": 1, "select": { "issue": 4 } });
    let scoped = json!({ "repo": "acme/app", "goal": goal });
    let mut next = scoped.clone();
    next["count"] = json!(1);
    next["in_progress"] = json!([4]);
    rpc_ok(sock, "refine.next", next).await;
    let running = LaneRecord {
        state: LaneState::Running,
        ..starting_lane(&Uuid::new_v4().to_string(), "acme/app", 5, 1)
    };
    store.insert_lane(running).await.unwrap();
    rpc_ok(sock, "plan", scoped).await;
    let record = one("scoped plan", log.take());
    let session = record["session"].as_str().unwrap();
    let (repo, selected) = session.split_once(' ').unwrap();
    assert_eq!(repo, "acme/app");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(selected).unwrap(),
        goal
    );
    assert_eq!(list(&record, "in_flight_refinements"), json!([4]));
    assert_eq!(record["occupied_slots"], 1);
    assert_eq!(record["active_lanes"], 1);
    assert_eq!(
        list(&record, "eligible_issue_revisions"),
        json!([{ "issue": 4, "revision": sha256_hex(EPIC_BODY.as_bytes()) }])
    );
    rpc_ok(sock, "plan", plan).await;
    assert_eq!(
        list(&one("repository plan", log.take()), "in_flight_refinements"),
        json!([])
    );
    drop(logging);
    h.shutdown().await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum DuringWait {
    MoveWallClock(i64),
    Revoke,
    Shutdown,
}

#[tokio::test]
async fn an_idle_wait_ends_on_the_first_clock_and_yields_to_terminal_causes() {
    const NOW: i64 = 1_800_000_000;
    const LANE_UID: u32 = 3001;
    let long = Duration::from_secs(1800);
    let prompt = Duration::ZERO..Duration::from_secs(60);
    let full = long..long + Duration::from_secs(1);
    let cases = [
        (
            DuringWait::MoveWallClock(1_801),
            "heartbeat_timeout",
            prompt.clone(),
        ),
        (
            DuringWait::MoveWallClock(60),
            "heartbeat_timeout",
            full.clone(),
        ),
        (
            DuringWait::MoveWallClock(-86_400),
            "heartbeat_timeout",
            full,
        ),
        (
            DuringWait::MoveWallClock(3_600),
            "capability_expired",
            prompt.clone(),
        ),
        (DuringWait::Revoke, "capability_revoked", prompt.clone()),
        (DuringWait::Shutdown, "shutdown", prompt),
    ];
    for (action, reason, window) in cases {
        let tmp = TempDir::new().unwrap();
        let secret = CapabilitySecret::new([0x42; 32]);
        let mut cfg = DaemonConfig::in_dir(tmp.path());
        let lane_sock = tmp.path().join("run/foremand-lane.sock");
        cfg.lane_socket_path = Some(lane_sock.clone());
        let lane_user = |uid| UidGidIdentity {
            uid,
            gid: uid,
            supplementary_gids: vec![],
        };
        cfg.lane_identity = LaneIdentityPolicy::DropUidGid {
            primary: lane_user(LANE_UID),
            routed: lane_user(LANE_UID + 1),
        };
        let clock = AtomicClock::arc(NOW);
        let h = ForemandBuilder::new(cfg)
            .with_clock(clock.clone())
            .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Normal,
            )))
            .with_authenticator(Arc::new(SwitchPeerAuth::new(LANE_UID)))
            .start()
            .await
            .unwrap();
        h.core()
            .store
            .upsert_repo(make_repo("acme/app"))
            .await
            .unwrap();
        let (attempt_id, cap_id) = (Uuid::new_v4(), Uuid::new_v4());
        let exp_unix = NOW + 3_600;
        let token = sign_capability(
            &secret,
            &CapClaims {
                cap_id,
                aud: CapabilityAudience::Relay,
                repo: "acme/app".into(),
                issue: 7,
                attempt_id,
                account: LaneAccount::Primary,
                exp_unix,
                workflow_grants: Vec::new(),
            },
        )
        .unwrap();
        h.core()
            .store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                pid: Some(std::process::id()),
                start_time_ns: Some(1),
                capability_id: Some(cap_id.to_string()),
                token_sha256: Some(sha256_hex(token.as_bytes())),
                token_exp_unix: Some(exp_unix),
                started_at: NOW,
                ..starting_lane(&attempt_id.to_string(), "acme/app", 7, 1)
            })
            .await
            .unwrap();

        tokio::time::pause();
        let mut sub = UnixStream::connect(&lane_sock).await.unwrap();
        let request = RpcRequest::new(
            "events.subscribe",
            json!({ "capability": token, "repo": "acme/app", "max_wait_secs": 1800 }),
        );
        write_json_frame(&mut sub, &request, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
        while h.core().event_subscriber_count() == 0 {
            tokio::task::yield_now().await;
        }
        let start = tokio::time::Instant::now();
        let mut daemon = Some(h);
        match action {
            DuringWait::MoveWallClock(secs) => clock.advance(secs),
            DuringWait::Revoke => daemon
                .as_ref()
                .unwrap()
                .core()
                .unregister_capability(cap_id, Some(exp_unix)),
            DuringWait::Shutdown => tokio::time::resume(),
        }
        let stop = async {
            if matches!(action, DuringWait::Shutdown) {
                daemon.take().unwrap().shutdown().await.unwrap();
            }
        };
        let (payload, ()) = tokio::join!(frame(&mut sub), stop);
        assert!(
            matches!(&payload, RpcPayload::StreamDone { result } if result["reason"] == reason),
            "{action:?}: {payload:?}"
        );
        assert!(
            window.contains(&start.elapsed()),
            "{action:?}: {:?}",
            start.elapsed()
        );
        if let Some(daemon) = daemon {
            tokio::time::resume();
            daemon.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn events_batch_starts_once_on_live_or_lag_recovery() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.event_broadcast_capacity = 1;
    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(2000)))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .start()
        .await
        .unwrap();
    tokio::time::pause();
    // An idle paused Tokio runtime auto-advances even while SQLite's writer thread is active.
    let runtime = tokio::runtime::Handle::current();
    let publish = |count| {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                runtime.block_on(async {
                    for i in 1..=count {
                        h.core().emit_event(notice_ev("acme/app", i)).await.unwrap();
                    }
                })
            });
        });
    };
    for count in [1, 3] {
        let since = h.core().latest_event_cursor().await.unwrap();
        let mut sub = subscribe(
            &h,
            json!({"since_seq":since,"batch_window_ms":1500,"max_wait_secs":1}),
        )
        .await;
        while h.core().event_subscriber_count() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), frame(&mut sub))
                .await
                .is_err()
        );
        let start = tokio::time::Instant::now();
        publish(count);
        for i in 1..=count {
            assert!(
                matches!(frame(&mut sub).await, RpcPayload::StreamChunk{result} if result["seq"] == since + i)
            );
        }
        tokio::time::advance(Duration::from_millis(500)).await;
        publish(1);
        assert!(
            matches!(frame(&mut sub).await, RpcPayload::StreamChunk{result} if result["seq"] == since + count + 1)
        );
        assert!(
            matches!(frame(&mut sub).await, RpcPayload::StreamDone{result} if result["reason"] == "batch_complete" && result["sent"] == count + 1)
        );
        assert_deadline(start, Duration::from_millis(1500));
    }
    tokio::time::resume();
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn events_subscribe_replays_streams_live_recovers_lag_and_releases_permit_on_eof() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.event_broadcast_capacity = 2;
    cfg.max_rpc_connections = 1;

    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(2_000)))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .start()
        .await
        .unwrap();
    h.core()
        .register_repo(RegisterRepoInput {
            repo: "acme/app".into(),
            checkout_path: None,
            default_branch: None,
            default_sha: None,
            config_yaml: None,
            config_sha: None,
        })
        .await
        .unwrap();
    for i in 1..=2 {
        h.core().emit_event(notice_ev("Acme/App", i)).await.unwrap();
    }

    let mut sub = UnixStream::connect(h.socket_path()).await.unwrap();
    let req = RpcRequest::new(
        "events.subscribe",
        json!({"repo": "acme/app", "since_seq": 1, "limit": 6}),
    );
    let req_id = req.id;
    write_json_frame(&mut sub, &req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();

    let mut r = FrameReader::new();
    let f1: RpcResponse = r
        .read_json_frame(&mut sub, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    let ev1: PersistedWatchEvent = serde_json::from_value(f1.result().unwrap().clone()).unwrap();
    assert_eq!(ev1.seq, 2);
    assert_eq!(ev1.repo, "acme/app");

    for i in 3..=7 {
        h.core().emit_event(notice_ev("Acme/App", i)).await.unwrap();
    }
    let mut seqs = vec![ev1.seq];
    loop {
        let f: RpcResponse = r
            .read_json_frame(&mut sub, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(f.id, req_id);
        match f.payload {
            RpcPayload::StreamChunk { result } => seqs.push(
                serde_json::from_value::<PersistedWatchEvent>(result)
                    .unwrap()
                    .seq,
            ),
            RpcPayload::StreamDone { result } => {
                assert_eq!(
                    (&result["reason"], &result["sent"]),
                    (&json!("limit_reached"), &json!(6))
                );
                break;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(seqs, vec![2, 3, 4, 5, 6, 7]);
    let eof: Option<RpcResponse> = r
        .read_json_frame(&mut sub, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert!(eof.is_none());
    drop(sub);

    let mut idle = UnixStream::connect(h.socket_path()).await.unwrap();
    let idle_req = RpcRequest::new(
        "events.subscribe",
        json!({"repo": "acme/app", "since_seq": 7}),
    );
    write_json_frame(&mut idle, &idle_req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    h.core().emit_event(notice_ev("Acme/App", 8)).await.unwrap();
    let mut idle_r = FrameReader::new();
    let live_f: RpcResponse = idle_r
        .read_json_frame(&mut idle, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_value::<PersistedWatchEvent>(live_f.result().unwrap().clone())
            .unwrap()
            .seq,
        8
    );
    drop(idle);

    let mut drain_sub = wait_until_async(Duration::from_secs(5), || async {
        let mut s = UnixStream::connect(h.socket_path()).await.ok()?;
        let req = RpcRequest::new("ping", json!({}));
        write_json_frame(&mut s, &req, MAX_CONTROL_FRAME_BYTES)
            .await
            .ok()?;
        let resp: RpcResponse = FrameReader::new()
            .read_json_frame(&mut s, MAX_CONTROL_FRAME_BYTES)
            .await
            .ok()??;
        resp.is_ok().then_some(s)
    })
    .await
    .expect("subscriber permit not released on EOF");

    let drain_req = RpcRequest::new(
        "events.subscribe",
        json!({"since_seq": 8, "batch_window_ms":30000, "max_wait_secs":3600}),
    );
    let drain_id = drain_req.id;
    write_json_frame(&mut drain_sub, &drain_req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    h.core().emit_event(notice_ev("acme/app", 9)).await.unwrap();
    let mut drain_r = FrameReader::new();
    let f9: RpcResponse = drain_r
        .read_json_frame(&mut drain_sub, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f9.id, drain_id);

    let (shutdown_res, done_frame) = tokio::join!(
        h.shutdown(),
        drain_r.read_json_frame::<RpcResponse, _>(&mut drain_sub, MAX_CONTROL_FRAME_BYTES)
    );
    shutdown_res.unwrap();
    let done = done_frame.unwrap().unwrap();
    assert_eq!(done.id, drain_id);
    assert!(matches!(
        done.payload,
        RpcPayload::StreamDone { ref result } if result["reason"] == json!("shutdown")
    ));
}

#[tokio::test]
async fn non_founder_peer_credentials_are_rejected_without_response() {
    let tmp = TempDir::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    struct CountingAuth(PeerCredentials, Arc<AtomicUsize>);
    impl PeerAuthenticator for CountingAuth {
        fn authenticate(
            &self,
            _stream: &UnixStream,
        ) -> Result<PeerCredentials, foreman_ipc::IpcError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(self.0)
        }
    }

    let creds = PeerCredentials {
        uid: 999,
        gid: 999,
        pid: Some(42),
    };
    let h = ForemandBuilder::new(DaemonConfig::in_dir(tmp.path()))
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_founder_policy(FounderPeerPolicy::for_uid(501))
        .with_authenticator(Arc::new(CountingAuth(creds, Arc::clone(&calls))))
        .start()
        .await
        .unwrap();

    let mut s = UnixStream::connect(h.socket_path()).await.unwrap();
    let _ = write_json_frame(
        &mut s,
        &RpcRequest::new("ping", json!({})),
        MAX_CONTROL_FRAME_BYTES,
    )
    .await;
    let res = FrameReader::new()
        .read_json_frame::<RpcResponse, _>(&mut s, MAX_CONTROL_FRAME_BYTES)
        .await;
    assert!(matches!(res, Ok(None) | Err(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    h.shutdown().await.unwrap();
}

#[test]
fn foremand_cli_render_launchagent_and_flag_conflicts() {
    let bin = env!("CARGO_BIN_EXE_foremand");
    let conflict = Command::new(bin)
        .args([
            "--socket",
            "/tmp/x.sock",
            "render-launchagent",
            "--home",
            "/tmp/h",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));

    let ok = Command::new(bin)
        .args(["render-launchagent", "--home", "/tmp/foreman-cli-test"])
        .output()
        .unwrap();
    assert!(ok.status.success());
    let stdout = String::from_utf8(ok.stdout).unwrap();
    assert!(stdout.contains("/tmp/foreman-cli-test/Library/Logs/foreman/foremand.out.log"));
    assert!(!stdout.contains('~'));
}

#[tokio::test]
async fn plan_holds_ready_issues_until_open_pr_files_are_hydrated_for_current_head() {
    let tmp = TempDir::new().unwrap();
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(1_700_000_000))).await;
    let sock = h.socket_path();

    assert!(
        rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "default_sha": "a".repeat(40), "config_yaml": CFG_YAML }),
        )
        .await
        .is_ok()
    );
    let store = &h.core().store;
    store.upsert_issue(control_issue()).await.unwrap();
    for (num, path) in [(4, "src/ready.rs"), (5, "src/shared.rs")] {
        store
            .upsert_issue(issue_rec(num, "Feature", true, Some(path)))
            .await
            .unwrap();
    }
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    seed_green_main(store).await;

    let head_sha = "1".repeat(40);
    store
        .upsert_pull(PullRecord {
            branch: "feat/unlinked-20".into(),
            mergeable_local: MergeableLocal::Clean,
            ..make_pull("acme/app", 20, &head_sha, &"a".repeat(40))
        })
        .await
        .unwrap();

    let p_missing = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    let mv = p_missing.result().unwrap();
    assert_eq!(mv["plan"]["batch"], json!([]));
    assert!(
        mv["plan"]["ready"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["admitted"] == json!(false))
    );

    store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 20,
            head_sha: &"0".repeat(40),
            files: vec!["src/other.rs".into()],
            updated_at: 1_700_000_010,
        })
        .await
        .unwrap();
    let p_stale = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    assert_eq!(p_stale.result().unwrap()["plan"]["batch"], json!([]));

    store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 20,
            head_sha: &head_sha,
            files: vec!["src/shared.rs".into()],
            updated_at: 1_700_000_010,
        })
        .await
        .unwrap();
    let p_ready = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    let rv = p_ready.result().unwrap();
    assert_eq!(rv["plan"]["batch"], json!([4]));
    let ready_map: std::collections::HashMap<u64, bool> = rv["plan"]["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["number"].as_u64().unwrap(),
                i["admitted"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(ready_map.get(&4), Some(&true));
    assert_eq!(ready_map.get(&5), Some(&false));

    h.shutdown().await.unwrap();
}

#[derive(Default)]
struct StalledPing(Notify);

impl BrokerClient for StalledPing {
    fn mint_capability(
        &self,
        _: MintLaneCapRequest,
    ) -> BoxFuture<'_, ForemandResult<MintedLaneCapability>> {
        unreachable!()
    }

    fn revoke_capability(&self, _: Uuid, _: Option<i64>) -> BoxFuture<'_, ForemandResult<bool>> {
        unreachable!()
    }

    fn ping(&self) -> BoxFuture<'_, ForemandResult<BrokerPingResult>> {
        Box::pin(async {
            self.0.notify_one();
            std::future::pending().await
        })
    }

    fn rate_limit_snapshot(&self) -> BoxFuture<'_, ForemandResult<serde_json::Value>> {
        unreachable!()
    }
}

#[tokio::test]
async fn bootstrap_returns_retryable_timeout_when_broker_ping_stalls() {
    let tmp = TempDir::new().unwrap();
    let broker = Arc::new(StalledPing::default());
    let h = ForemandBuilder::new(DaemonConfig::in_dir(tmp.path()))
        .without_lifecycle()
        .with_broker(broker.clone())
        .with_sidecar_endpoints(no_sidecars(tmp.path()))
        .start()
        .await
        .unwrap();
    h.core()
        .store
        .upsert_repo(RepoRecord {
            config_yaml: Some(CFG_YAML.into()),
            ..make_repo("acme/app")
        })
        .await
        .unwrap();

    tokio::time::pause();
    for op in ["bootstrap", "bootstrap.startup"] {
        let sock = h.socket_path().to_path_buf();
        let mut bootstrap =
            tokio::spawn(async move { rpc(&sock, op, json!({ "repo": "acme/app" })).await });
        tokio::select! {
            () = broker.0.notified() => {}
            response = &mut bootstrap => panic!("{op} returned before pinging: {response:?}"),
        }
        let start = tokio::time::Instant::now();
        let response = tokio::time::timeout(Duration::from_millis(255), bootstrap)
            .await
            .expect("bootstrap returned after the broker deadline")
            .unwrap();
        assert_deadline(start, Duration::from_millis(250));
        let payload = response.result().unwrap();
        assert_eq!(
            payload["broker"],
            json!({ "available": false, "retryable": true, "error": "timeout" })
        );
        assert_eq!(payload["plan"]["repo"], "acme/app");
        if op == "bootstrap.startup" {
            assert_eq!(payload["readiness"]["ready"], false);
            assert!(
                payload["readiness"]["uncovered"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row.get("subject").is_none())
            );
        }
    }
    tokio::time::resume();
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_event_streams_deliver_repo_and_rate_limit_events_without_host_pressure()
-> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(2_000))).await;
    let sock = h.socket_path();
    let params = json!({"repo": "Acme/App"});
    assert!(
        rpc(
            sock,
            "repo.register",
            json!({"repo": "acme/app", "config_yaml": CFG_YAML}),
        )
        .await
        .is_ok()
    );
    h.core().emit_event(notice_ev("Acme/App", 1)).await?;
    h.core().emit_event(notice_ev("Acme/Other", 2)).await?;
    for op in ["bootstrap", "status"] {
        let response = rpc(sock, op, params.clone()).await;
        assert_eq!(
            response.result().map(|r| &r["event_cursor"]),
            Some(&json!(1)),
            "{op}"
        );
    }
    assert_eq!(
        rpc(sock, "status", json!({}))
            .await
            .result()
            .map(|r| &r["event_cursor"]),
        Some(&json!(2))
    );

    let mut live = subscribe(&h, json!({"repo": "Acme/App", "limit": 3})).await;
    assert!(
        matches!(frame(&mut live).await, RpcPayload::StreamChunk { result } if result["seq"] == 1)
    );
    let mut unscoped = subscribe(&h, json!({"since_seq": 1, "limit": 2})).await;
    assert!(
        matches!(frame(&mut unscoped).await, RpcPayload::StreamChunk { result } if result["seq"] == 2)
    );
    h.core()
        .emit_event(WatchEvent::HostPressureChanged {
            level: PressureLevel::Warn,
            free_ratio: 0.125,
            swap_used_bytes: 0,
            reason: None,
            ts_unix: 2_000,
        })
        .await?;
    assert!(
        matches!(frame(&mut unscoped).await, RpcPayload::StreamChunk { result }
            if result["seq"] == 3 && result["repo"] == "_global" && result["event"]["type"] == "host_pressure_changed")
    );
    for op in ["bootstrap", "status"] {
        let response = rpc(sock, op, params.clone()).await;
        assert_eq!(
            response.result().map(|r| &r["event_cursor"]),
            Some(&json!(3)),
            "{op}"
        );
    }
    h.core()
        .emit_event(WatchEvent::RateLimitAlert {
            resource: "core".into(),
            remaining: 0,
            reset_unix: 2_060,
            ts_unix: 2_000,
        })
        .await?;
    let mut replay = subscribe(&h, json!({"repo": "Acme/App", "limit": 2})).await;
    assert!(
        matches!(frame(&mut replay).await, RpcPayload::StreamChunk { result } if result["seq"] == 1)
    );
    assert!(
        matches!(frame(&mut replay).await, RpcPayload::StreamChunk { result }
            if result["seq"] == 4 && result["event"]["type"] == "rate_limit_alert")
    );
    assert!(
        matches!(frame(&mut replay).await, RpcPayload::StreamDone { result } if result["sent"] == 2)
    );
    h.core().emit_event(notice_ev("acme/other", 5)).await?;
    h.core().emit_event(notice_ev("acme/app", 6)).await?;
    assert!(
        matches!(frame(&mut live).await, RpcPayload::StreamChunk { result } if result["seq"] == 4)
    );
    assert!(
        matches!(frame(&mut live).await, RpcPayload::StreamChunk { result } if result["seq"] == 6)
    );
    assert!(
        matches!(frame(&mut live).await, RpcPayload::StreamDone { result } if result["sent"] == 3)
    );
    h.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn founder_notice_record_commits_the_notice_and_event_together() -> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let h = start_core_daemon(tmp.path(), AtomicClock::arc(2_000)).await;
    let store = &h.core().store;
    let params = json!({
        "repo": "Acme/App", "cause": "pr-clean-disarmed", "pr": 42, "message": "Review #42"
    });
    store
        .write_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_notice_event BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT, 'test event write failure'); END;",
            )?;
            Ok(())
        })
        .await?;
    let failed = rpc(h.socket_path(), "founder_notice.record", params.clone()).await;
    assert!(failed.error().is_some(), "{failed:?}");
    assert!(store.list_notices(None, true).await?.is_empty());
    assert!(store.query_events_since(None, 0, 10).await?.is_empty());
    store
        .write_conn(|conn| {
            conn.execute_batch("DROP TRIGGER reject_notice_event;")?;
            Ok(())
        })
        .await?;

    let recorded = rpc_ok(h.socket_path(), "founder_notice.record", params).await;
    assert_eq!(recorded["action"], "recorded");
    let notice_id = recorded["notice"]["notice_id"].as_str().unwrap();
    let notice = store.get_notice(notice_id).await?.unwrap();
    assert_eq!(
        (notice.issue, notice.pr, notice.acknowledged),
        (None, Some(42), false)
    );
    let events = store.query_events_since(Some("acme/app"), 0, 10).await?;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        serde_json::from_str::<WatchEvent>(&events[0].payload_json)?,
        WatchEvent::NoticeEmitted { notice_id: id, message, .. }
            if id == notice_id && message == notice.message
    ));
    h.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn notice_ack_previews_and_dismisses_every_open_notice_id() -> ForemandResult<()> {
    let tmp = TempDir::new()?;
    let now = 2_000;
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(now))).await;
    let store = &h.core().store;
    for notice_id in ["notice-1", "wake-2", "founder-notice:blocked-step:3"] {
        store
            .upsert_notice(NoticeRecord {
                notice_id: notice_id.to_owned(),
                repo: "acme/app".to_owned(),
                kind: NoticeKind::Warning,
                message: "fixture warning".to_owned(),
                issue: Some(1),
                pr: None,
                acknowledged: false,
                created_at: now,
                updated_at: now,
            })
            .await?;
        for (dry_run, changed, acknowledged) in [
            (true, true, false),
            (false, true, true),
            (true, false, true),
            (false, false, true),
        ] {
            let response = rpc(
                h.socket_path(),
                "notice.ack",
                json!({"notice_id": notice_id, "dry_run": dry_run}),
            )
            .await;
            assert_eq!(
                response.result(),
                Some(&json!({"notice_id": notice_id, "acknowledged": changed, "dry_run": dry_run})),
                "{response:?}"
            );
            assert_eq!(
                store
                    .get_notice(notice_id)
                    .await?
                    .map(|notice| notice.acknowledged),
                Some(acknowledged)
            );
        }
    }
    let response = rpc(
        h.socket_path(),
        "notice.ack",
        json!({"notice_id": "missing"}),
    )
    .await;
    assert_eq!(
        response.result(),
        Some(&json!({"notice_id": "missing", "acknowledged": false, "dry_run": false}))
    );
    h.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_and_status_report_the_same_revision_as_the_event_cursor() {
    let tmp = TempDir::new().unwrap();
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(1_700_000_000))).await;
    let sock = h.socket_path();
    assert!(
        rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "config_yaml": CFG_YAML }),
        )
        .await
        .is_ok()
    );

    for idx in 0..8 {
        for (op, field) in [
            ("bootstrap", "notices"),
            ("bootstrap.startup", "notices"),
            ("status", "open_notices"),
        ] {
            let msg = format!("concurrent-{op}-{idx}");
            let (read_resp, notify_resp) = tokio::join!(
                rpc(sock, op, json!({ "repo": "acme/app" })),
                rpc(
                    sock,
                    "notify",
                    json!({ "repo": "acme/app", "kind": "info", "message": msg }),
                ),
            );
            let rv = read_resp.result().unwrap();
            let notice_id = notify_resp.result().unwrap()["notice"]["notice_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let seen = rv[field]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["notice_id"].as_str() == Some(notice_id.as_str()));
            let cursor = rv["event_cursor"].as_i64().unwrap();
            let events = h
                .core()
                .store
                .query_events_since(Some("acme/app"), 0, 64)
                .await
                .unwrap();
            let notice = events
                .iter()
                .find(|ev| ev.payload_json.contains(&notice_id))
                .unwrap();
            assert_eq!(
                seen,
                notice.seq <= cursor,
                "{op} notice {notice_id} at cursor {cursor}"
            );
            if op == "bootstrap.startup" {
                let action_seen = rv["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|action| action["notice_id"] == notice_id);
                assert_eq!(action_seen, seen);
            }
        }
    }

    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn recorded_role_selection_preserves_status_and_bootstrap_schema() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(1_700_000_000)))
        .with_sidecar_endpoints(no_sidecars(tmp.path()))
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    rpc_ok(
        sock,
        "repo.register",
        json!({"repo":"acme/app", "config_yaml":CFG_YAML}),
    )
    .await;
    let id = Uuid::new_v4().to_string();
    let mut lane = starting_lane(&id, "acme/app", 3, 1);
    lane.role_selection = Some(LaneRoleSelection {
        harness: HarnessKind::Claude,
        model: Some("sonnet".into()),
        effort: Some("low".into()),
    });
    h.core().store.insert_lane(lane).await.unwrap();

    let mut errors = Vec::new();
    for (op, schema) in [("status", "v2-status"), ("bootstrap", "bootstrap")] {
        let report = rpc_ok(sock, op, json!({"repo":"acme/app"})).await;
        assert_eq!(report["lanes"][0]["attempt_id"], id);
        if let Err(error) = validate_command_result(schema, &report) {
            errors.push((schema, error));
        }
    }
    h.shutdown().await.unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn live_lane_for_closed_issue_occupies_running_slot_and_caps_batch() {
    let tmp = TempDir::new().unwrap();
    let cfg_one_slot = "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 1\n  max_running: 1\n";
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(1_700_000_000))).await;
    let sock = h.socket_path();
    assert!(
        rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "default_sha": "a".repeat(40), "config_yaml": cfg_one_slot }),
        )
        .await
        .is_ok()
    );
    let store = &h.core().store;
    store.upsert_issue(control_issue()).await.unwrap();
    let mut closed_issue = issue_rec(3, "Feature", true, Some("src/closed.rs"));
    closed_issue.state = "closed".into();
    store.upsert_issue(closed_issue).await.unwrap();
    store
        .upsert_issue(issue_rec(4, "Feature", true, Some("src/ready.rs")))
        .await
        .unwrap();
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    seed_green_main(store).await;

    let rows = store
        .reserve_lanes_atomic(
            "acme/app",
            vec![LaneReservation {
                attempt_id: Uuid::new_v4().to_string(),
                issue: 3,
                route: "default".into(),
                account: LaneAccount::Primary,
                role: None,
                skill: None,
                role_selection: None,
                workspace_path: None,
                capability_id: None,
                started_at: 1_700_000_000,
                workflow_grants: Vec::new(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    store
        .transition_lane(
            &rows[0].attempt_id,
            LaneTransition::Running {
                pid: Some(4242),
                start_time_ns: Some(1),
                thread_id: None,
            },
        )
        .await
        .unwrap();

    let resp = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    let pv = resp.result().unwrap();
    let running_issues: Vec<u64> = pv["plan"]["running"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["issue"].as_u64())
        .collect();
    assert!(running_issues.contains(&3), "running={running_issues:?}");
    assert_eq!(pv["plan"]["batch"], json!([]));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconcile_ignores_historical_merged_prs_for_reopened_issue_attempts() {
    let tmp = TempDir::new().unwrap();
    let h = start_core_daemon(tmp.path(), Arc::new(AtomicClock::new(1_700_002_000))).await;
    let sock = h.socket_path();
    assert!(
        rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "config_yaml": CFG_YAML }),
        )
        .await
        .is_ok()
    );
    let store = &h.core().store;
    let base_pr = |number: u64, issue: u64, updated_at: i64| PullRecord {
        state: "merged".into(),
        branch: format!("feat/{issue}-pr-{number}"),
        closing_issues: vec![issue],
        auto_merge: true,
        mergeable_local: MergeableLocal::Clean,
        updated_at,
        ..make_pull("acme/app", number, &"b".repeat(40), &"a".repeat(40))
    };

    store
        .upsert_pull(base_pr(30, 7, 1_700_002_500))
        .await
        .unwrap();
    store
        .upsert_pull(base_pr(31, 8, 1_700_001_000))
        .await
        .unwrap();
    store
        .upsert_pull(base_pr(32, 9, 1_700_002_000))
        .await
        .unwrap();

    let mk = |issue: u64, started_at: i64| LaneReservation {
        attempt_id: Uuid::new_v4().to_string(),
        issue,
        route: "default".into(),
        account: LaneAccount::Primary,
        role: None,
        skill: None,
        role_selection: None,
        workspace_path: None,
        capability_id: None,
        started_at,
        workflow_grants: Vec::new(),
    };
    let a8_1 = store
        .reserve_lanes_atomic("acme/app", vec![mk(8, 1_700_000_500)])
        .await
        .unwrap()
        .unwrap();
    store
        .transition_lane(
            &a8_1[0].attempt_id,
            LaneTransition::Running {
                pid: Some(4800),
                start_time_ns: Some(1),
                thread_id: None,
            },
        )
        .await
        .unwrap();
    store
        .transition_lane(
            &a8_1[0].attempt_id,
            LaneTransition::Merged {
                pr_number: Some(31),
                ended_at: 1_700_000_800,
            },
        )
        .await
        .unwrap();

    for (issue, started_at, bind_pr) in [
        (7, 1_700_000_500, None),
        (8, 1_700_000_900, None),
        (9, 1_700_001_500, Some(32)),
    ] {
        let rows = store
            .reserve_lanes_atomic("acme/app", vec![mk(issue, started_at)])
            .await
            .unwrap()
            .unwrap();
        store
            .transition_lane(
                &rows[0].attempt_id,
                LaneTransition::Running {
                    pid: Some(5000 + issue as u32),
                    start_time_ns: Some(1),
                    thread_id: None,
                },
            )
            .await
            .unwrap();
        if let Some(pr_num) = bind_pr {
            store
                .transition_lane(
                    &rows[0].attempt_id,
                    LaneTransition::ParkedArmed {
                        pr_number: Some(pr_num),
                    },
                )
                .await
                .unwrap();
        }
    }

    let rec = rpc(sock, "reconcile", json!({ "repo": "acme/app" })).await;
    let verified_prs: Vec<u64> = rec.result().unwrap()["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["action"] == json!("verify_merged_pr"))
        .filter_map(|a| a["pr_number"].as_u64())
        .collect();
    assert_eq!(verified_prs, vec![32]);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn disarmed_pr_age_stays_stable_across_updated_at_bumps_and_auto_merge_disarm() {
    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(AtomicClock::new(1_700_000_000));
    let h = start_core_daemon(tmp.path(), Arc::clone(&clock)).await;
    let sock = h.socket_path();
    assert!(
        rpc(
            sock,
            "repo.register",
            json!({ "repo": "acme/app", "default_sha": "a".repeat(40), "config_yaml": CFG_YAML }),
        )
        .await
        .is_ok()
    );
    let store = &h.core().store;
    store.upsert_issue(control_issue()).await.unwrap();
    for (num, path) in [(40, "src/p40.rs"), (41, "src/p41.rs")] {
        store
            .upsert_issue(issue_rec(num, "Feature", true, Some(path)))
            .await
            .unwrap();
    }

    let mut p40 = PullRecord {
        branch: "feat/40-disarmed".into(),
        closing_issues: vec![40],
        checks_json: r#"[{"name":"CI","state":"success"}]"#.into(),
        mergeable_local: MergeableLocal::Clean,
        updated_at: 1_700_000_000,
        ..make_pull("acme/app", 40, &"4".repeat(40), &"a".repeat(40))
    };
    let mut p41 = PullRecord {
        number: 41,
        branch: "feat/41-armed".into(),
        head_sha: "5".repeat(40),
        closing_issues: vec![41],
        auto_merge: true,
        ..p40.clone()
    };
    store.upsert_pull(p40.clone()).await.unwrap();
    store.upsert_pull(p41.clone()).await.unwrap();
    store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 40,
            head_sha: &p40.head_sha,
            files: vec!["src/p40.rs".into()],
            updated_at: 1_700_000_000,
        })
        .await
        .unwrap();
    store
        .set_pr_files(PrFilesUpdate {
            repo: "acme/app",
            pr_number: 41,
            head_sha: &p41.head_sha,
            files: vec!["src/p41.rs".into()],
            updated_at: 1_700_000_000,
        })
        .await
        .unwrap();

    let t0 = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    assert!(
        t0.result().unwrap()["pr_attention"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    clock.advance(2_100);
    p40.updated_at = 1_700_002_100;
    p41.auto_merge = false;
    p41.updated_at = 1_700_002_100;
    store.upsert_pull(p40.clone()).await.unwrap();
    store.upsert_pull(p41.clone()).await.unwrap();

    let t1 = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    let att1 = t1.result().unwrap()["pr_attention"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        att1.iter()
            .any(|a| a["pr"] == json!(40) && a["reason"] == json!("disarmed")),
        "p40 should fire disarmed despite updated_at bump: {att1:?}"
    );
    assert!(
        !att1.iter().any(|a| a["pr"] == json!(41)),
        "p41 was just disarmed and should still be within threshold: {att1:?}"
    );

    clock.advance(2_100);
    p41.updated_at = 1_700_004_200;
    store.upsert_pull(p41).await.unwrap();
    let t2 = rpc(
        sock,
        "plan",
        json!({ "repo": "acme/app", "today": "2026-12-10" }),
    )
    .await;
    let att2 = t2.result().unwrap()["pr_attention"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        att2.iter()
            .any(|a| a["pr"] == json!(41) && a["reason"] == json!("disarmed")),
        "p41 should fire disarmed using stable disabled_at: {att2:?}"
    );

    h.shutdown().await.unwrap();
}

#[test]
fn pr_attention_keeps_parked_owner_after_failed_provisioning() {
    let mut parked = starting_lane("parked", "acme/app", 4, 1);
    parked.state = LaneState::ParkedArmed;
    let mut failed = starting_lane("failed", "acme/app", 4, 2);
    failed.state = LaneState::Retired;
    failed.retirement = Some(LaneRetirement::WithoutProcess);
    let pull = PullRecord {
        closing_issues: vec![4],
        mergeable_local: MergeableLocal::Conflicting,
        auto_merge: true,
        ..make_pull("acme/app", 10, &"b".repeat(40), &"a".repeat(40))
    };
    let attention = compute_pr_attention(
        &parse_config(CFG_YAML).unwrap(),
        PrAttentionRows {
            issues: &[],
            pulls: &[pull],
            lanes: &[parked, failed],
            timestamps: &HashMap::new(),
            late_conflict_disarms: &BTreeMap::new(),
            reviewer_app_id: None,
        },
        DateTime::from_timestamp(1_700_000_010, 0).unwrap(),
    );
    assert_eq!(attention[0].owner.lane, OwnerLaneState::ParkedArmed);
}

#[test]
fn late_conflict_disarm_silences_only_its_own_pull_and_head() {
    use LateConflictDisarmPhase::{Held, Pending};
    let head = "b".repeat(40);
    let other_head = "c".repeat(40);
    let upper_head = head.to_ascii_uppercase();
    for (phase, marked_pr, marked_head, pull_head, silenced) in [
        (Held, 10, &head, &head, true),
        (Held, 10, &upper_head, &head, true),
        (Held, 10, &other_head, &head, false),
        (Held, 11, &head, &head, false),
        (Held, 10, &String::new(), &String::new(), false),
        (Pending, 10, &head, &head, false),
    ] {
        let disarm = LateConflictDisarmRecord {
            head_sha: marked_head.clone(),
            blocker: 4,
            recorded_at: 1_700_000_000,
            phase,
        };
        let attention = compute_pr_attention(
            &parse_config(CFG_YAML).unwrap(),
            PrAttentionRows {
                issues: &[],
                pulls: &[make_pull("acme/app", 10, pull_head, &"a".repeat(40))],
                lanes: &[],
                timestamps: &HashMap::new(),
                late_conflict_disarms: &BTreeMap::from([(marked_pr, disarm)]),
                reviewer_app_id: None,
            },
            DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        );
        assert_eq!(
            attention.is_empty(),
            silenced,
            "{phase:?} marker on #{marked_pr} at {marked_head:?}: {attention:?}"
        );
    }
}

#[test]
fn plan_treats_a_base_abbreviating_the_default_head_as_fresh() {
    let head_sha = "8d832c70d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6";
    let repo = RepoRecord {
        default_sha: Some(head_sha.to_owned()),
        config_yaml: Some(CFG_YAML.into()),
        ..make_repo("acme/app")
    };
    let main_commits = [MainCommit {
        oid: head_sha.to_owned(),
        checks: vec![SnapshotCheck {
            name: "CI".to_owned(),
            state: "success".to_owned(),
            ..SnapshotCheck::default()
        }],
    }];
    let (empty_files, empty_ts) = (HashMap::new(), HashMap::new());
    let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let catalog = complete_repo_catalog("main", repo.config_yaml.as_deref());

    for (base, admitted) in [
        (&head_sha[..7], true),
        (&head_sha[..12], true),
        (head_sha, true),
        ("8d832c8", false),
        ("bbbbbbbbbbbb", false),
    ] {
        let mut issue = issue_rec(4, "Feature", true, None);
        issue.body = agent_issue_body_with_base(base, "src/ready.rs");
        let issues = [control_issue(), issue];
        let computed = compute_repo_plan(RepoPlanInput {
            repo: &repo,
            issues: &issues,
            relations: &[],
            pulls: &[],
            pr_files: &empty_files,
            pr_timestamps: &empty_ts,
            base_comparisons: None,
            main_commits: Some(&main_commits),
            lanes: &[],
            late_conflict_disarms: &BTreeMap::new(),
            goal: None,
            exclude_issues: None,
            today_override: Some("2026-12-10"),
            relation_completeness: RelationCompleteness::complete(),
            now_utc: now,
            repo_catalog: Some(&catalog),
            reviewer_app_id: None,
        })
        .unwrap();
        let row = computed.plan.ready.iter().find(|r| r.number == 4).unwrap();
        assert_eq!(row.admitted, admitted, "base {base}: {:?}", row.reasons);
        if admitted {
            assert_eq!(computed.plan.batch, vec![4], "base {base}");
        } else {
            assert!(computed.plan.batch.is_empty(), "base {base}");
            assert_eq!(
                row.reasons,
                vec!["lane base freshness comparison unavailable".to_owned()],
                "base {base}"
            );
        }
    }
}

#[test]
fn plan_fails_closed_without_base_freshness_evidence_and_honors_base_comparisons() {
    let old_base = "b".repeat(40);
    let head_sha = "a".repeat(40);
    let repo_with_sha = RepoRecord {
        default_sha: Some(head_sha.clone()),
        config_yaml: Some(CFG_YAML.into()),
        ..make_repo("acme/app")
    };
    let repo_no_sha = RepoRecord {
        default_sha: None,
        ..repo_with_sha.clone()
    };

    let mut i4 = issue_rec(4, "Feature", true, None);
    i4.body = agent_issue_body_with_base(&old_base, "src/ready.rs");
    let mut i5 = issue_rec(5, "Feature", true, None);
    i5.body = agent_issue_body_with_base(&old_base, "src/changed.rs");
    let issues = [control_issue(), i4, i5];
    let main_commits = [MainCommit {
        oid: head_sha,
        checks: vec![SnapshotCheck {
            name: "CI".to_owned(),
            state: "success".to_owned(),
            ..SnapshotCheck::default()
        }],
    }];
    let (empty_files, empty_ts) = (HashMap::new(), HashMap::new());
    let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let run_plan = |repo: &RepoRecord,
                    issues: &[IssueRecord],
                    base_comparisons: Option<&HashMap<String, BaseComparison>>| {
        let catalog = complete_repo_catalog(&repo.default_branch, repo.config_yaml.as_deref());
        compute_repo_plan(RepoPlanInput {
            repo,
            issues,
            relations: &[],
            pulls: &[],
            pr_files: &empty_files,
            pr_timestamps: &empty_ts,
            base_comparisons,
            main_commits: Some(&main_commits),
            lanes: &[],
            late_conflict_disarms: &BTreeMap::new(),
            goal: None,
            exclude_issues: None,
            today_override: Some("2026-12-10"),
            relation_completeness: RelationCompleteness::complete(),
            now_utc: now,
            repo_catalog: Some(&catalog),
            reviewer_app_id: None,
        })
        .unwrap()
    };

    for repo in [&repo_with_sha, &repo_no_sha] {
        let computed = run_plan(repo, &issues, None);
        assert!(computed.plan.batch.is_empty());
        assert!(computed.plan.ready.iter().all(|r| !r.admitted));
    }

    let comparisons = HashMap::from([(
        old_base.clone(),
        BaseComparison {
            status: ComparisonStatus::Ahead,
            files: vec!["src/changed.rs".to_owned()],
            truncated: false,
            texts: None,
        },
    )]);
    let computed = run_plan(&repo_with_sha, &issues, Some(&comparisons));
    assert_eq!(computed.plan.batch, vec![4]);
    assert!(
        computed
            .plan
            .ready
            .iter()
            .any(|r| r.number == 4 && r.admitted)
    );
    assert!(!computed.plan.ready.iter().any(|r| r.number == 5));

    let cfg_one_slot = "contract: 2\nareas: [core]\ncontrol_issue: 99\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 1\n  max_running: 1\n";
    let repo_one_slot = RepoRecord {
        config_yaml: Some(cfg_one_slot.into()),
        ..repo_with_sha
    };
    let mut held_first = issue_rec(1, "Feature", true, None);
    held_first.body = agent_issue_body_with_base(&old_base, "src/shared.rs");
    let fresh_second = issue_rec(2, "Feature", true, Some("src/shared.rs"));
    let slot_issues = [issues[0].clone(), held_first, fresh_second];
    let slot_plan = run_plan(&repo_one_slot, &slot_issues, None);
    assert_eq!(slot_plan.plan.batch, vec![2]);
    let item1 = slot_plan.plan.ready.iter().find(|r| r.number == 1).unwrap();
    assert!(!item1.admitted);
    assert!(
        item1
            .reasons
            .iter()
            .any(|r| r == "lane base freshness comparison unavailable")
    );
    assert!(
        slot_plan
            .plan
            .ready
            .iter()
            .find(|r| r.number == 2)
            .unwrap()
            .admitted
    );
}

#[tokio::test]
async fn live_admission_reuses_comparisons_until_the_default_head_changes() {
    let dir = TempDir::new().unwrap();
    let tracker = Arc::new(MockTrackerClient::new(1));
    let daemon = start_freshness_daemon(dir.path(), tracker.clone()).await;
    let core = daemon.core();
    let repo = "acme/app";
    let base = "bbbbbbb";
    let head = "a".repeat(40);
    tracker.state().compare_responses.insert(
        format!("{base}...{head}"),
        json!({"status": "ahead", "files": [{"filename": "src/unrelated.rs"}]}),
    );
    seed_base_issue(core, 4, base, "src/ready.rs").await;
    let socket = daemon.socket_path();
    let launched = rpc_ok(
        socket,
        "launch",
        json!({"repo": repo, "issues": [4], "dry_run": true}),
    )
    .await;
    assert_eq!(launched["launched"][0]["issue"], 4);
    assert_eq!(
        core.plan_repo("Acme/App", None, None)
            .await
            .unwrap()
            .plan
            .batch,
        [4]
    );

    let handover = rpc_ok(socket, "handover.generate", json!({"repo": repo})).await;
    assert_eq!(handover["ready"][0]["admitted"], true);
    let state = rpc_ok(socket, "repo.state", json!({"repo": repo})).await;
    assert_eq!(state["issues"][0]["state"], "ready");
    assert_eq!(
        compare_calls(&tracker),
        [format!("/repos/{repo}/compare/{base}...{head}?per_page=1")]
    );

    let new_head = "c".repeat(40);
    tracker.state().compare_responses.insert(
        format!("{base}...{new_head}"),
        json!({"status": "ahead", "files": [{"filename": "src/moved.rs", "previous_filename": "src/ready.rs"}]}),
    );
    let webhooks = WhClient::new(daemon.webhook_addr().unwrap(), Some("base-comparison-test"));
    for (delivery, sha) in [("advance", &new_head), ("rewind", &head)] {
        webhooks.ok("push", delivery, json!({
            "repository": {"full_name": repo}, "ref": "refs/heads/main", "after": sha, "forced": true,
        })).await;
        let expected = if sha == &new_head {
            "refinable"
        } else {
            "ready"
        };
        let state = rpc_ok(socket, "repo.state", json!({"repo": repo})).await;
        assert_eq!(state["issues"][0]["state"], expected);
    }
    let events = core
        .store
        .query_events_since(Some(repo), 0, 100)
        .await
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        serde_json::from_str::<WatchEvent>(&event.payload_json).unwrap(),
        WatchEvent::RefinableChanged { issues, candidates, .. } if issues == [4] && candidates == [4]
    )));
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "became_ready")
    );
    assert_eq!(compare_calls(&tracker).len(), 3);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_comparisons_hydrate_only_watched_text_and_retry_missing_evidence() {
    let dir = TempDir::new().unwrap();
    let tracker = Arc::new(MockTrackerClient::new(1));
    let daemon = start_freshness_daemon(dir.path(), tracker.clone()).await;
    let core = daemon.core();
    let repo = "acme/app";
    let base = "bbbbbbb";
    let head = "a".repeat(40);
    let files = [
        "docs/guide.md",
        "docs/soft.md",
        "CHANGELOG.md",
        "package.json",
        "docs/large.md",
        "src/later.ts",
    ];
    let mut changes: Vec<_> = files.iter().map(|name| json!({"filename": name})).collect();
    changes.push(json!({"filename": "src/new.rs", "previous_filename": "src/old.rs"}));
    tracker.state().compare_responses.insert(
        format!("{base}...{head}"),
        json!({"status": "ahead", "files": changes}),
    );
    for (file, before, after) in [
        (
            "docs/guide.md",
            "## Overview\nStable\n## Details\nOld\n",
            "## Overview\nStable\n## Details\nNew\n",
        ),
        (
            "docs/large.md",
            "## Overview\nStable\n",
            "## Overview\nStable\n",
        ),
        (
            "CHANGELOG.md",
            "# Changelog\n\n## 1.0\n",
            "# Changelog\n\n## 1.1\n\n## 1.0\n",
        ),
        (
            "package.json",
            r#"{"name":"app","version":"1.0"}"#,
            r#"{"name":"app","version":"1.1"}"#,
        ),
        (
            "src/later.ts",
            "export function tracked() { return 1; }",
            "export function tracked() { return 1; }\nexport const detail = 2;",
        ),
    ] {
        for (sha, source) in [(base, before), (head.as_str(), after)] {
            tracker
                .state()
                .file_at_ref
                .insert(format!("{sha}:{file}"), Some(source.to_owned()));
        }
    }
    tracker.override_response(Arc::new(move |_, _, call| {
        let RecordedCall::GraphqlQuery(query, vars) = call else { return None };
        (query.contains("isTruncated") && vars["expr"] == format!("{head}:docs/large.md")).then(|| {
            Ok(json!({"repository": {"object": {"text": "## Overview\nStable\n", "isTruncated": true}}}))
        })
    }));
    for (number, touches) in [
        (4, "docs/guide.md#overview"),
        (5, "docs/guide.md#details"),
        (6, "src/old.rs"),
        (7, "docs/soft.md#log"),
        (8, "package.json, CHANGELOG.md"),
        (9, "docs/large.md#overview"),
    ] {
        seed_base_issue(core, number, base, touches).await;
    }
    let plan = core.plan_repo(repo, None, None).await.unwrap().plan;
    assert_eq!(plan.batch, [4, 7, 8]);
    let socket = daemon.socket_path();
    let next = rpc_ok(socket, "refine.next", json!({"repo": repo})).await;
    assert_eq!(next["candidates"], json!([5, 6, 9]));
    let brief = rpc_ok(socket, "refine.brief", json!({"repo": repo, "issue": 5})).await;
    let mut changed_files: Vec<_> = files
        .into_iter()
        .chain(["src/new.rs", "src/old.rs"])
        .collect();
    changed_files.sort_unstable();
    assert_eq!(brief["brief"]["changed_files"], json!(changed_files));
    assert!(
        brief["brief"]["stale"][0]
            .as_str()
            .unwrap()
            .contains("docs/guide.md#details")
    );
    assert!(!tracker.calls().iter().any(|call| matches!(call,
        RecordedCall::GraphqlQuery(_, vars) if vars["expr"].as_str().is_some_and(|expr| expr.ends_with(":docs/soft.md"))
    )));

    seed_base_issue(core, 10, base, "src/later.ts#tracked").await;
    tracker.fail_when(|call| {
        matches!(call, RecordedCall::GraphqlQuery(_, vars)
        if vars["expr"].as_str().is_some_and(|expr| expr.ends_with(":src/later.ts")))
    });
    let plan = core.plan_repo(repo, None, None).await.unwrap().plan;
    assert!(plan.refinable.iter().any(|issue| issue.number == 10));
    tracker.clear_faults();
    let plan = core.plan_repo(repo, None, None).await.unwrap().plan;
    assert!(plan.ready.iter().any(|issue| issue.number == 10));
    assert!(plan.refinable.iter().any(|issue| issue.number == 9));
    assert_eq!(compare_calls(&tracker).len(), 1);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_comparisons_cache_missing_bases_and_retry_failed_bases_independently() {
    let dir = TempDir::new().unwrap();
    let tracker = Arc::new(MockTrackerClient::new(1));
    let daemon = start_freshness_daemon(dir.path(), tracker.clone()).await;
    let core = daemon.core();
    let repo = "acme/app";
    tracker.override_response(Arc::new(|_, _, call| {
        let RecordedCall::RestGet(path) = call else {
            return None;
        };
        let status = match path.split_once("/compare/")?.1.split_once("...")?.0 {
            "bbbbbbb" => 404,
            "ccccccc" => 422,
            "ddddddd" => 500,
            _ => return None,
        };
        Some(Err(ForemandError::GitHub(if status == 404 {
            GitHubError::NotFound {
                message: "synthetic missing base".into(),
            }
        } else {
            GitHubError::Api {
                status,
                message: "synthetic comparison failure".into(),
                body: None,
            }
        })))
    }));
    for (number, base) in [
        (4, "bbbbbbb"),
        (5, "ccccccc"),
        (6, "ddddddd"),
        (7, "eeeeeee"),
    ] {
        seed_base_issue(core, number, base, &format!("src/{number}.rs")).await;
    }
    let plan = core.plan_repo(repo, None, None).await.unwrap().plan;
    assert_eq!(plan.batch, [7]);
    assert!(plan.ready.iter().any(|issue| {
        issue.number == 6
            && issue
                .reasons
                .iter()
                .any(|r| r == "lane base freshness comparison unavailable")
    }));
    assert_eq!(compare_calls(&tracker).len(), 4);
    tracker.clear_faults();
    tracker.clear();
    let next = rpc_ok(daemon.socket_path(), "refine.next", json!({"repo": repo})).await;
    assert_eq!(next["candidates"], json!([4, 5]));
    for (number, base) in [(4, "bbbbbbb"), (5, "ccccccc")] {
        let brief = rpc_ok(
            daemon.socket_path(),
            "refine.brief",
            json!({"repo": repo, "issue": number}),
        )
        .await;
        assert_eq!(
            brief["brief"]["stale"],
            json!([format!("stale: base {base} not found")])
        );
    }
    assert_eq!(
        core.plan_repo(repo, None, None).await.unwrap().plan.batch,
        [6, 7]
    );
    assert_eq!(
        compare_calls(&tracker),
        [format!(
            "/repos/{repo}/compare/ddddddd...{}?per_page=1",
            "a".repeat(40)
        )]
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failing_main_checks_leave_planning_and_refinement_open_and_stay_recorded() {
    let dir = TempDir::new().unwrap();
    let daemon = start_freshness_daemon(dir.path(), Arc::new(MockTrackerClient::new(1))).await;
    let core = daemon.core();
    let repo = "acme/app";
    let mut record = core.store.get_repo(repo).await.unwrap().unwrap();
    let config = CFG_YAML.replace("[CI]", "[CI, Visual QA]");
    record.config_yaml = Some(format!(
        "{config}release:\n  checks: [publish]\ndesign:\n  skill: pair:design\nvisual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: [ui/**]\n      recipes: [recipes/screen#header]\n"
    ));
    let config_yaml = record.config_yaml.clone();
    core.store.upsert_repo(record).await.unwrap();
    seed_repo_catalog(core, repo, "main", config_yaml.as_deref());
    let base = "a".repeat(40);
    seed_base_issue(core, 4, &base, "src/ready.rs").await;
    let mut draft = issue_rec(5, "Feature", false, None);
    draft.body = agent_issue_body_with_base(&base, "src/draft.rs");
    draft.labels.push("spec: draft".into());
    let mut design = issue_rec(6, "Feature", false, None);
    design.body = format!("{EPIC_BODY}\n## Foreman\n```yaml\ndesign:\n  for: 5\n```\n");
    design.labels.push("spec: draft".into());
    for issue in [draft, design] {
        core.store.upsert_issue(issue).await.unwrap();
    }
    let goal = json!({"version": 1, "select": {"any": [{"issue": 4}, {"issue": 5}, {"issue": 6}]}});

    for (ci, publish) in [
        ("SUCCESS", "SUCCESS"),
        ("FAILURE", "SKIPPED"),
        ("CANCELLED", "SKIPPED"),
        ("SUCCESS", "FAILURE"),
    ] {
        let case = format!("CI {ci}, publish {publish}");
        let commits = vec![StoredMainHealthCommit {
            oid: base.clone(),
            checks: [("CI", ci), ("publish", publish)]
                .map(|(name, state)| StoredCommitCheck {
                    name: name.to_owned(),
                    state: state.to_owned(),
                    ..StoredCommitCheck::default()
                })
                .to_vec(),
        }];
        core.store
            .replace_main_health_commits(repo, commits.clone())
            .await
            .unwrap();
        for params in [json!({"repo": repo}), json!({"repo": repo, "goal": goal})] {
            let plan = rpc_ok(daemon.socket_path(), "plan", params.clone()).await["plan"].clone();
            assert_eq!(plan["recovery"]["stopped"], false, "{case}");
            assert_eq!(plan["recovery"]["incidents"], json!([]), "{case}");
            assert_eq!(plan["recovery"]["associated"], true, "{case}");
            assert!(plan["scope"].get("recovery").is_none(), "{case}");
            assert_eq!(plan["batch"], json!([4]), "{case}: {plan}");
            let next = rpc_ok(daemon.socket_path(), "refine.next", params).await;
            assert_eq!(next["candidates"], json!([6, 5]), "{case}: {next}");
        }
        let recorded = core.store.list_main_health_commits(repo).await.unwrap();
        assert_eq!(recorded, Some(commits), "{case}");
    }
    daemon.shutdown().await.unwrap();
}

async fn start_freshness_daemon(dir: &Path, tracker: Arc<MockTrackerClient>) -> ForemandDaemon {
    let config = test_daemon_config(dir, Some("base-comparison-test"));
    let daemon = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(1_797_166_800)))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_sidecar_endpoints(no_sidecars(dir))
        .with_tracker_write(tracker)
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let config_yaml = format!("{CFG_YAML}  soft_doc_touches: ['docs/soft.md#log']\n");
    core.store
        .upsert_repo(RepoRecord {
            default_sha: Some("a".repeat(40)),
            config_yaml: Some(config_yaml.clone()),
            ..make_repo("acme/app")
        })
        .await
        .unwrap();
    seed_repo_catalog(core, "acme/app", "main", Some(&config_yaml));
    core.store.upsert_issue(control_issue()).await.unwrap();
    core.set_relation_completeness("acme/app", RelationCompleteness::complete());
    seed_green_main(&core.store).await;
    daemon
}

async fn seed_base_issue(core: &foremand::DaemonCore, number: u64, base: &str, touches: &str) {
    let mut issue = issue_rec(number, "Feature", true, None);
    issue.body = agent_issue_body_with_base(base, touches);
    core.store.upsert_issue(issue).await.unwrap();
}

fn compare_calls(tracker: &MockTrackerClient) -> Vec<String> {
    tracker
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            RecordedCall::RestGet(path) if path.contains("/compare/") => Some(path),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn lane_skill_survives_repository_config_changes_on_resume() {
    let dir = TempDir::new().unwrap();
    let h = start_skill_daemon(dir.path()).await;
    let store = &h.core().store;
    let mut repo = RepoRecord {
        default_sha: Some("a".repeat(40)),
        config_yaml: Some(format!(
            "{CFG_YAML}implementer:\n  skill: original:implement\ndesign:\n  skill: original:design\n"
        )),
        ..make_repo("acme/app")
    };
    store.upsert_repo(repo.clone()).await.unwrap();
    seed_green_main(store).await;
    h.core()
        .set_relation_completeness("acme/app", RelationCompleteness::complete());
    store.upsert_issue(control_issue()).await.unwrap();
    let mut launched = Vec::new();
    for (issue, design, expected) in [
        (4, true, "original:design"),
        (5, false, "original:implement"),
    ] {
        store
            .upsert_issue(skill_issue(issue, design))
            .await
            .unwrap();
        let lane = run_skill_lane(&h, issue, None).await;
        assert!(lane_prompt(&lane).contains(&format!("Run {expected} ")));
        assert_eq!(lane.skill.as_deref(), Some(expected));
        launched.push((lane, expected));
    }

    let mut legacy = Vec::new();
    for (issue, design, expected) in [(6, false, "current:implement"), (7, true, "current:design")]
    {
        let id = Uuid::new_v4().to_string();
        let mut lane = starting_lane(&id, "acme/app", issue, 1);
        lane.state = LaneState::Exited;
        lane.route = "codex".to_owned();
        lane.workspace_path = Some(
            h.try_lifecycle()
                .unwrap()
                .workspaces_root()
                .join(format!("primary/legacy-{issue}"))
                .to_string_lossy()
                .into_owned(),
        );
        store
            .upsert_issue(skill_issue(issue, design))
            .await
            .unwrap();
        store.insert_lane(lane).await.unwrap();
        legacy.push((issue, id, expected));
    }
    let lanes = rpc_ok(
        h.socket_path(),
        "repo.lanes",
        json!({ "repo": "acme/app", "all": true }),
    )
    .await;
    for row in lanes["lanes"].as_array().unwrap() {
        validate_command_result("v2-lane-row", row).unwrap();
        if legacy
            .iter()
            .any(|(_, id, _)| row["attempt_id"] == id.as_str())
        {
            assert!(row.get("skill").is_none());
        } else {
            let (_, expected) = launched
                .iter()
                .find(|(lane, _)| row["attempt_id"] == lane.attempt_id)
                .unwrap();
            assert_eq!(row["skill"], *expected);
        }
    }
    assert_eq!(
        lanes["lanes"].as_array().unwrap().len(),
        launched.len() + legacy.len()
    );

    repo.config_yaml = Some(format!(
        "{CFG_YAML}implementer:\n  skill: current:implement\ndesign:\n  skill: current:design\n"
    ));
    store.upsert_repo(repo).await.unwrap();
    store.upsert_issue(skill_issue(4, false)).await.unwrap();
    for (lane, expected) in launched {
        let resumed = run_skill_lane(&h, lane.issue, Some(&lane.attempt_id)).await;
        assert!(lane_prompt(&resumed).contains(&format!("Continue {expected},")));
        assert_eq!(resumed.skill, lane.skill);
    }
    for (issue, id, expected) in legacy {
        let resumed = run_skill_lane(&h, issue, Some(&id)).await;
        let prompt = lane_prompt(&resumed);
        assert!(
            prompt.contains(&format!("Continue {expected},")),
            "{prompt}"
        );
        assert_eq!(resumed.skill, None);
    }
    h.shutdown().await.unwrap();
}

fn skill_issue(issue: u64, design: bool) -> IssueRecord {
    let mut record = issue_rec(issue, "Task", true, Some("src/skill.rs"));
    if design {
        record.body = record
            .body
            .replace("```yaml\n", "```yaml\ndesign: {for: 90}\n");
    }
    record
}

async fn start_skill_daemon(dir: &Path) -> ForemandDaemon {
    let mut cfg = test_daemon_config(dir, None);
    cfg.default_lane_program = None;
    cfg.pair_system_config_path = dir.join("pair-system.json");
    cfg.pair_user_config_path = Some(dir.join("absent-user-pair.json"));
    fs::create_dir_all(cfg.roles_file_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg.roles_file_path,
        json!({
            "version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z",
            "roles":{
                "implementer":{"model":"gpt-6.1-sol","effort":"high"},
                "designer":{"model":"gpt-6.1-sol","effort":"high"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let script = dir.join("record-harness-args");
    fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$@\" > prompt-args\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    cfg.harness_commands.insert(HarnessKind::Codex, script);
    ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(1_700_000_000)))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_sidecar_endpoints(no_sidecars(dir))
        .start()
        .await
        .unwrap()
}

async fn run_skill_lane(h: &ForemandDaemon, issue: u64, attempt_id: Option<&str>) -> LaneRecord {
    let mut events = h.core().subscribe_events();
    let id = if let Some(id) = attempt_id {
        let resumed = rpc_ok(h.socket_path(), "resume", json!({ "attempt_id": id })).await;
        resumed["attempt_id"].as_str().unwrap().to_owned()
    } else {
        let launched = rpc_ok(
            h.socket_path(),
            "launch",
            json!({ "repo": "acme/app", "issues": [issue] }),
        )
        .await;
        launched["launched"][0]["attempt_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let attempt = Uuid::parse_str(&id).unwrap();
    loop {
        if let WatchEvent::LaneExited {
            attempt_id, exit, ..
        } = events.recv().await.unwrap().event
            && attempt_id == attempt
        {
            assert_eq!(exit, LaneExitOutcome::Exited { code: 0 });
            break;
        }
    }
    h.core().store.get_lane(&id).await.unwrap().unwrap()
}

fn lane_prompt(lane: &LaneRecord) -> String {
    let workspace = Path::new(lane.workspace_path.as_deref().unwrap());
    fs::read_to_string(workspace.join("prompt-args")).unwrap()
}

#[tokio::test]
async fn verify_lane_capability_fails_closed_when_pending_revocations_read_fails() {
    use foreman_protocol::{CapabilityAudience, ERR_INTERNAL};
    use foremand::{BrokerClient, MintLaneCapRequest};

    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.broker_socket_path = tmp.path().join("missing-broker.sock");
    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_clock(Arc::new(AtomicClock::new(1_700_000_000)))
        .with_sidecar_endpoints(no_sidecars(tmp.path()))
        .start()
        .await
        .unwrap();
    let (core, attempt_id) = (h.core(), Uuid::new_v4());
    let minted = InMemoryBrokerClient::new()
        .mint_capability(MintLaneCapRequest {
            aud: CapabilityAudience::Relay,
            repo: "acme/app".into(),
            issue: 7,
            attempt_id,
            account: LaneAccount::Primary,
            ttl_secs: 3600,
            workflow_grants: Vec::new(),
        })
        .await
        .unwrap();
    core.register_minted_capability(&minted);
    core.store.upsert_repo(make_repo("acme/app")).await.unwrap();
    let res = LaneReservation {
        attempt_id: attempt_id.to_string(),
        issue: 7,
        route: "default".into(),
        account: LaneAccount::Primary,
        role: None,
        skill: None,
        role_selection: None,
        workspace_path: None,
        capability_id: Some(minted.cap_id.to_string()),
        started_at: 1_700_000_000,
        workflow_grants: Vec::new(),
    };
    core.store
        .reserve_lanes_atomic("acme/app", vec![res])
        .await
        .unwrap()
        .unwrap();
    let run = LaneTransition::Running {
        pid: Some(42),
        start_time_ns: Some(1),
        thread_id: None,
    };
    core.store
        .transition_lane(&attempt_id.to_string(), run)
        .await
        .unwrap();

    let peer = PeerCredentials {
        uid: 501,
        gid: 20,
        pid: Some(42),
    };
    let tok = secrecy::ExposeSecret::expose_secret(&minted.token);
    assert!(core.verify_lane_capability(tok, peer, 501).await.is_ok());

    core.store
        .write_tx(|tx| Ok(tx.execute_batch("DROP TABLE pending_revocations;")?))
        .await
        .unwrap();
    assert_eq!(
        core.verify_lane_capability(tok, peer, 501)
            .await
            .unwrap_err()
            .code,
        ERR_INTERNAL
    );
    let _ = core
        .revoke_or_enqueue_capability(Uuid::new_v4(), Some(1_700_003_600))
        .await;
    assert_eq!(
        core.verify_lane_capability(tok, peer, 501)
            .await
            .unwrap_err()
            .code,
        ERR_INTERNAL
    );
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn founder_socket_preserves_full_per_uid_concurrency_while_lane_socket_halves_it() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.max_rpc_connections = 4;
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    let h = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_sidecar_endpoints(no_sidecars(tmp.path()))
        .start()
        .await
        .unwrap();

    let ping_on = |sock: std::path::PathBuf| async move {
        let mut s = UnixStream::connect(&sock).await.unwrap();
        write_json_frame(
            &mut s,
            &RpcRequest::new("ping", json!({})),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .ok()?;
        let r: RpcResponse = FrameReader::new()
            .read_json_frame(&mut s, MAX_CONTROL_FRAME_BYTES)
            .await
            .ok()??;
        r.is_ok().then_some(s)
    };
    let mut founder = Vec::new();
    for _ in 0..4 {
        founder.push(
            ping_on(h.socket_path().to_path_buf())
                .await
                .expect("founder conn"),
        );
    }
    drop(founder);
    let lane_sock = h.lane_socket_path().unwrap().to_path_buf();
    let mut lane = Vec::new();
    for _ in 0..2 {
        lane.push(ping_on(lane_sock.clone()).await.expect("lane conn"));
    }
    assert!(
        ping_on(lane_sock).await.is_none(),
        "3rd lane conn must be capped"
    );
    drop(lane);
    h.shutdown().await.unwrap();
}

const HELD_SECRET: &str = "held-delivery-test";
const HELD_GRACE: Duration = Duration::from_secs(3_600);

#[derive(Default)]
struct HeldChecks {
    entered: Notify,
    release: Notify,
    ended: Notify,
    drop_gate: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

struct HeldCheck<'a>(&'a HeldChecks);

impl Drop for HeldCheck<'_> {
    fn drop(&mut self) {
        self.0.ended.notify_one();
        let gate = self.0.drop_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = tokio::task::block_in_place(|| gate.recv());
        }
    }
}

impl TrackerDeltaClient for HeldChecks {
    fn fetch_issues_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        unreachable!()
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        unreachable!()
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
        unreachable!()
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        unreachable!()
    }

    fn fetch_pull_checks<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaCheckRun>>>> {
        Box::pin(async {
            let _check = HeldCheck(self);
            self.entered.notify_one();
            self.release.notified().await;
            Ok(Some(vec![DeltaCheckRun {
                name: "CI".into(),
                state: "SUCCESS".into(),
                issuer: None,
                id: None,
                app_id: None,
            }]))
        })
    }
}

async fn start_held_daemon(
    dir: &Path,
    checks: Arc<HeldChecks>,
    stop_grace: Duration,
) -> ForemandDaemon {
    let mut config = test_daemon_config(dir, Some(HELD_SECRET));
    config.default_stop_grace = stop_grace;
    let daemon = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::new(AtomicClock::new(1_797_166_800)))
        .with_sidecar_endpoints(no_sidecars(dir))
        .with_delta_client(checks)
        .start()
        .await
        .unwrap();
    let store = &daemon.core().store;
    store.upsert_repo(make_repo("acme/app")).await.unwrap();
    store
        .upsert_pull(make_pull("acme/app", 7, &"a".repeat(40), &"b".repeat(40)))
        .await
        .unwrap();
    daemon
}

fn held_payload() -> serde_json::Value {
    json!({
        "action": "completed",
        "repository": { "full_name": "acme/app" },
        "check_suite": { "head_sha": "a".repeat(40), "pull_requests": [{ "number": 7 }] },
    })
}

async fn disconnect_while_held(daemon: &ForemandDaemon, checks: &HeldChecks) {
    let sender = WhClient::new(daemon.webhook_addr().unwrap(), Some(HELD_SECRET));
    sender.ok("ping", "processed", held_payload()).await;
    let body = held_payload().to_string();
    tokio::select! {
        reply = sender.raw(Some("check_suite"), Some("held"), None, body.as_bytes()) => {
            panic!("answered while held: {reply:?}")
        }
        () = checks.entered.notified() => {}
    }
}

async fn hold_writer(store: &Store) -> std::sync::mpsc::Sender<()> {
    let (entered, held) = oneshot::channel();
    let (open, gate) = std::sync::mpsc::channel();
    let store = store.clone();
    tokio::spawn(async move {
        store
            .write_conn(move |_| {
                entered.send(()).unwrap();
                let _ = gate.recv();
                Ok(())
            })
            .await
    });
    held.await.unwrap();
    open
}

async fn assert_deliveries_after_restart(dir: &Path, deliveries: &[(&str, bool)]) -> Store {
    let store = Store::open_with_config(
        test_daemon_config(dir, None).db_path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
    )
    .unwrap();
    for &(id, recorded) in deliveries {
        let is_new = store.record_webhook_delivery(id, Some("acme/app"), "ping", 1_797_166_800);
        assert_eq!(is_new.await.unwrap(), !recorded, "{id}");
    }
    store
}

#[tokio::test]
async fn webhook_delivery_finishes_after_its_sender_disconnects() {
    let dir = TempDir::new().unwrap();
    let checks = Arc::new(HeldChecks::default());
    let daemon = start_held_daemon(dir.path(), checks.clone(), HELD_GRACE).await;
    let core = Arc::clone(daemon.core());
    disconnect_while_held(&daemon, &checks).await;

    tokio::time::pause();
    let cancelled = tokio::time::timeout(Duration::from_secs(1), checks.ended.notified()).await;
    tokio::time::resume();
    assert!(cancelled.is_err(), "the disconnect cancelled the delivery");
    checks.release.notify_one();
    daemon.shutdown().await.unwrap();

    assert_eq!(core.webhook_stats.snapshot().deliveries_total, 2);
    let store =
        assert_deliveries_after_restart(dir.path(), &[("processed", true), ("held", true)]).await;
    let pull = store.get_pull("acme/app", 7).await.unwrap().unwrap();
    let applied: serde_json::Value = serde_json::from_str(&pull.checks_json).unwrap();
    assert_eq!(applied[0]["name"], "CI");
}

#[tokio::test]
async fn shutdown_releases_an_unfinished_webhook_delivery_within_the_stop_grace() {
    let dir = TempDir::new().unwrap();
    let checks = Arc::new(HeldChecks::default());
    let daemon = start_held_daemon(dir.path(), checks.clone(), HELD_GRACE).await;
    disconnect_while_held(&daemon, &checks).await;

    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let (stopped, ()) = tokio::join!(daemon.shutdown(), async {
        checks.ended.notified().await;
        tokio::time::resume();
    });
    stopped.unwrap();
    assert!(start.elapsed() < HELD_GRACE, "{:?}", start.elapsed());
    assert_deliveries_after_restart(dir.path(), &[("processed", true), ("held", false)]).await;
}

#[tokio::test]
async fn shutdown_releases_an_unfinished_webhook_delivery_when_the_write_queue_is_full() {
    let dir = TempDir::new().unwrap();
    let checks = Arc::new(HeldChecks::default());
    let daemon = start_held_daemon(dir.path(), checks.clone(), HELD_GRACE).await;
    disconnect_while_held(&daemon, &checks).await;

    let store = daemon.core().store.clone();
    let open_writer = hold_writer(&store).await;
    let write = || {
        let store = store.clone();
        tokio::spawn(async move { store.write_conn(|_| Ok(())).await })
    };
    let queued: Vec<_> = (0..store.config().writer_queue_capacity)
        .map(|_| write())
        .collect();
    let refused = write();

    tokio::time::pause();
    let (stopped, ()) = tokio::join!(daemon.shutdown(), async {
        assert!(refused.await.unwrap().is_err());
        open_writer.send(()).unwrap();
    });
    stopped.unwrap();
    for write in queued {
        write.await.unwrap().unwrap();
    }
    assert_deliveries_after_restart(dir.path(), &[("processed", true), ("held", false)]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_releases_a_cancelled_webhook_delivery_that_is_slow_to_drop() {
    let dir = TempDir::new().unwrap();
    let (finish_drop, drop_gate) = std::sync::mpsc::channel();
    let checks = Arc::new(HeldChecks {
        drop_gate: Some(drop_gate).into(),
        ..HeldChecks::default()
    });
    let daemon = start_held_daemon(dir.path(), checks.clone(), Duration::ZERO).await;
    let core = Arc::clone(daemon.core());
    let sender = WhClient::new(daemon.webhook_addr().unwrap(), Some(HELD_SECRET));
    let reply = tokio::spawn(async move {
        let body = held_payload().to_string();
        sender
            .raw(Some("check_suite"), Some("held"), None, body.as_bytes())
            .await
    });
    checks.entered.notified().await;

    let open_writer = hold_writer(&core.store).await;
    let (stopped, ()) = tokio::join!(daemon.shutdown(), async {
        checks.ended.notified().await;
        open_writer.send(()).unwrap();
    });
    stopped.unwrap();
    finish_drop.send(()).unwrap();

    let expected = (503, json!({ "error": "webhook_interrupted" }));
    assert_eq!(reply.await.unwrap(), expected);
    assert_eq!(core.webhook_stats.snapshot().deliveries_total, 0);
    assert_deliveries_after_restart(dir.path(), &[("held", false)]).await;
}

struct HeldPullEvent {
    entered: Notify,
    gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl tracing::Subscriber for HeldPullEvent {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target() == "foremand::ingress::webhook::pulls"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {
        self.entered.notify_one();
        self.gate.lock().unwrap().recv().unwrap();
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn webhook_delivery_that_succeeds_after_the_store_closes_stays_recorded() {
    let dir = TempDir::new().unwrap();
    let (open, gate) = std::sync::mpsc::channel();
    let held = Arc::new(HeldPullEvent {
        entered: Notify::new(),
        gate: gate.into(),
    });
    // With a single dispatcher, tracing caches a callsite's interest from whichever thread hits
    // it first, so a parallel test without a subscriber would switch the event off.
    let _second_dispatcher = tracing::Dispatch::new(held.clone());
    let dispatch = tracing::Dispatch::new(held.clone());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&dispatch)))
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let daemon = start_held_daemon(dir.path(), Arc::default(), Duration::ZERO).await;
        let sender = WhClient::new(daemon.webhook_addr().unwrap(), Some(HELD_SECRET));
        let reply = tokio::spawn(async move {
            let body = json!({ "repository": { "full_name": "acme/app" } }).to_string();
            sender
                .raw(Some("pull_request"), Some("late"), None, body.as_bytes())
                .await
        });
        held.entered.notified().await;
        daemon.shutdown().await.unwrap();
        open.send(()).unwrap();

        let (status, reply) = reply.await.unwrap();
        assert_eq!((status, &reply["status"]), (200, &json!("processed")));
        assert_deliveries_after_restart(dir.path(), &[("late", true)]).await;
    });
}

fn tracker_daemon_args(root: &Path) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/tracker.yml");
    let workflow: serde_json::Value =
        serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let script = workflow["jobs"]["lint"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Lint tracker")
        .and_then(|step| step["run"].as_str())
        .unwrap();
    let (setup, _) = script.split_once("target/debug/foremand ").unwrap();
    let out = Command::new("bash")
        .arg("-c")
        .arg(format!(
            r#"mktemp() {{ printf '%s\n' "$TRACKER_ROOT"; }}
{setup}
trap - EXIT
printf '%s\n' "${{daemon_args[@]}}""#
        ))
        .env("TRACKER_ROOT", root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn tracker_workflow_daemon_starts_without_service_accounts() {
    let dir = TempDir::new().unwrap();
    let args = tracker_daemon_args(dir.path());
    let flag = |name: &str| {
        let at = args.iter().position(|arg| arg == name)?;
        args.get(at + 1).map(Path::new)
    };
    let config = flag("--config").map_or_else(DaemonConfig::default, |path| {
        DaemonConfig::from_file(path).unwrap()
    });
    resolve_sidecar_expected_peer_uid_with(
        flag("--broker-socket").unwrap_or(&config.broker_socket_path),
        SocketEndpoint::Broker,
        config.expected_broker_uid,
        foreman_ipc::current_euid(),
        &|_| Ok(None),
    )
    .expect("the workflow's broker socket must not need a service account");
    assert!(
        config.lane_identity.restricted_users().is_empty(),
        "the workflow's lane identity must not need OS accounts"
    );

    let log_path = dir.path().join("test.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_foremand"))
            .args(&args)
            .env("HOME", dir.path())
            .env_remove("FOREMAN_GITHUB_TOKEN")
            .env_remove("FOREMAN_WEBHOOK_SECRET")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let socket = flag("--socket").unwrap();
    let ready = wait_until_async(HANG_GUARD, || {
        let exited = child.as_mut().unwrap().try_wait().unwrap().is_some();
        async move {
            let connected = UnixStream::connect(socket).await.is_ok();
            (connected || exited).then_some(connected)
        }
    })
    .await;
    assert!(
        matches!(ready, Ok(true)),
        "foremand did not become ready: {}",
        fs::read_to_string(&log_path).unwrap()
    );
    rpc_ok(socket, "ping", json!({})).await;
}

#[test]
fn foremand_binary_rejects_test_only_security_bypasses_in_config_yaml() {
    let tmp = TempDir::new().unwrap();
    for (name, yaml, variant) in [
        (
            "unsafe-user.yml",
            "lane_identity:\n  mode: unsafe_current_user_for_tests\n",
            "unsafe_current_user_for_tests",
        ),
        (
            "empty-dir.yml",
            "workspace_provisioning: empty_dir_for_tests\n",
            "empty_dir_for_tests",
        ),
    ] {
        let path = tmp.path().join(name);
        fs::write(&path, yaml).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_foremand"))
            .arg("--config")
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{name}: {:?}", out);
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains(variant)
                && (combined.contains("forbidden in production")
                    || combined.contains("unknown variant")),
            "{name} output={combined}"
        );
    }
}

#[tokio::test]
async fn founder_commands_project_the_repositories_they_may_have_changed() {
    const REPOS: [&str; 2] = ["acme/app", "acme/lib"];
    let dir = TempDir::new().unwrap();
    let daemon = ForemandBuilder::new(test_daemon_config(dir.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(1_797_166_800))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_sidecar_endpoints(no_sidecars(dir.path()))
        .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
        .start()
        .await
        .unwrap();
    daemon.trigger_watch_tick().await.unwrap();
    let store = &daemon.core().store;
    let sock = daemon.socket_path();
    for repo in REPOS {
        let record = RepoRecord {
            default_sha: Some("a".repeat(40)),
            config_yaml: Some(CFG_YAML.into()),
            last_sync_at: Some(1_797_166_800),
            ..make_repo(repo)
        };
        store.upsert_repo(record).await.unwrap();
        rpc_ok(sock, "verify", json!({"repo": repo})).await;
    }
    daemon.trigger_watch_tick().await.unwrap();

    let founder = json!({"kind": "founder"});
    let revision = "0".repeat(64);
    let intake = json!({"subject": 1, "destination": "Acme/Lib", "key": "api",
        "action": "organization-issue-intake", "target": {"mode": "existing", "existing": 2}});
    let writes = [
        ("verify", json!({})),
        (
            "tracker.issue_write",
            json!({"op": {"mode": "edit", "issue": 1, "add_label": "needs: decision"}}),
        ),
        (
            "tracker.decide",
            json!({"issue": 1, "question": "Q1", "summary": "Yes", "body": "Yes",
                "basis": founder, "expect_revision": revision}),
        ),
        (
            "tracker.hold",
            json!({"issue": 1, "until": 2, "reason": "Later"}),
        ),
        (
            "tracker.design",
            json!({"product": 1, "mode": {"mode": "file"}}),
        ),
        ("tracker.pr_close", json!({"pr": 1, "basis": founder})),
        ("tracker.pr_ready", json!({"pr": 1})),
        ("tracker.rearm", json!({})),
        ("tracker.disarm", json!({})),
        ("tracker.retire", json!({"issue": 1, "basis": founder})),
        (
            "refine.apply",
            json!({"issue": 1, "draft_body": "## Foreman"}),
        ),
        ("refine.refresh", json!({"issue": 1})),
        (
            "measure.ticket",
            json!({"issue": 1, "obligation": "query", "stage": "baseline"}),
        ),
        ("measure.claim", json!({"ticket_id": "ticket"})),
        (
            "measure.import",
            json!({"ticket_id": "ticket", "observation_json": "{}"}),
        ),
        (
            "measure.open_verification",
            json!({"pr": 1, "publish": true}),
        ),
        ("measure.refresh", json!({"pr": 1, "publish": true})),
    ];
    let mut cases = vec![
        ("tracker.issue_intake", intake.clone(), &REPOS[..]),
        (
            "tracker.design",
            json!({"product": 1, "mode": {"mode": "report"}}),
            &[],
        ),
        ("measure.open_verification", json!({"pr": 1}), &[]),
        ("measure.refresh", json!({"pr": 1}), &[]),
        ("refine.next", json!({}), &[]),
        ("refine.brief", json!({"issue": 1}), &[]),
        ("status", json!({}), &[]),
        ("plan", json!({}), &[]),
        ("reconcile", json!({}), &[]),
        ("bootstrap", json!({}), &[]),
        ("lint", json!({}), &[]),
        ("authority.show", json!({}), &[]),
        ("notify", json!({"kind": "info", "message": "Hello"}), &[]),
    ];
    for (op, params) in writes.into_iter().chain([("tracker.issue_intake", intake)]) {
        let mut preview = params.clone();
        preview["dry_run"] = json!(true);
        cases.push((op, preview, &[]));
        if op != "tracker.issue_intake" {
            cases.push((op, params, &REPOS[..1]));
        }
    }

    for (number, (op, mut params, projected)) in (100..).zip(cases) {
        params["repo"] = json!("Acme/App");
        let drift = async |state: &str| {
            for repo in REPOS {
                let touches = format!("src/{number}.rs");
                let issue = IssueRecord {
                    repo: repo.into(),
                    state: state.into(),
                    ..issue_rec(number, "Feature", true, Some(&touches))
                };
                store.upsert_issue(issue).await.unwrap();
            }
        };
        drift("open").await;
        let reply = rpc(sock, op, params.clone()).await;
        let code = reply.error().map(|error| error.code.as_str());
        let malformed = [Some(ERR_INVALID_PARAMS), Some(ERR_UNKNOWN_OP)].contains(&code);
        assert!(!malformed, "{op}: {reply:?}");
        daemon.trigger_watch_tick().await.unwrap();
        let events = store.query_events_since(None, 0, 1_000).await.unwrap();
        let mut announced: Vec<_> = events
            .iter()
            .filter(|row| {
                matches!(
                    serde_json::from_str(&row.payload_json).unwrap(),
                    WatchEvent::BecameReady { issue, .. } if issue == number
                )
            })
            .map(|row| row.repo.as_str())
            .collect();
        announced.sort_unstable();
        assert_eq!(announced, projected, "{op} {params}: {reply:?}");
        drift("closed").await;
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_disarm_is_announced_once_before_and_after_its_webhook() {
    const SECRET: &str = "disarm-echo";
    const NOW: i64 = 1_797_166_800;
    let dir = TempDir::new().unwrap();
    let tracker = Arc::new(MockTrackerClient::new(1));
    let daemon = ForemandBuilder::new(test_daemon_config(dir.path(), Some(SECRET)))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(NOW))
        .with_sidecar_endpoints(no_sidecars(dir.path()))
        .with_tracker_write(tracker.clone())
        .start()
        .await
        .unwrap();
    daemon.trigger_watch_tick().await.unwrap();
    let store = &daemon.core().store;
    let sock = daemon.socket_path();
    let (head, base) = ("b".repeat(40), "a".repeat(40));
    let record = RepoRecord {
        default_sha: Some(base.clone()),
        config_yaml: Some(CFG_YAML.into()),
        last_sync_at: Some(NOW),
        ..make_repo("acme/app")
    };
    store.upsert_repo(record).await.unwrap();
    let mut gated = issue_rec(42, "Feature", true, Some("src/a.rs"));
    gated.labels.push("needs: approval".into());
    store.upsert_issue(gated).await.unwrap();
    let pull = PullRecord {
        branch: "feat/42-a".into(),
        closing_issues: vec![42],
        auto_merge: true,
        updated_at: NOW,
        ..make_pull("acme/app", 7, &head, &base)
    };
    store.upsert_pull(pull).await.unwrap();
    let mut live = MockPull::open("feat/42-a", &head, vec![42]);
    live.node["autoMergeRequest"] = json!({"mergeMethod": "SQUASH"});
    tracker.seed_pull("acme/app", 7, live);
    let written_at = foreman_store::format_rfc3339_utc(NOW + 1);
    tracker.state().pull_write_time = Some(written_at.clone());
    rpc_ok(sock, "verify", json!({"repo": "acme/app"})).await;
    daemon.trigger_watch_tick().await.unwrap();

    let announced = async || {
        daemon.trigger_watch_tick().await.unwrap();
        let events = store.query_events_since(None, 0, 100).await.unwrap();
        let types = events.iter().map(|row| {
            let event: serde_json::Value = serde_json::from_str(&row.payload_json).unwrap();
            json!([event["type"], event["pr_number"], event["reason"]])
        });
        types.collect::<Vec<_>>()
    };
    assert!(announced().await.is_empty());
    let result = rpc_ok(sock, "tracker.disarm", json!({"repo": "acme/app"})).await;
    assert_eq!(result["results"][0]["action"], "disarmed", "{result}");
    let expected = [json!(["pr_attention_changed", 7, "disarmed"])];
    assert_eq!(announced().await, expected);

    let client = WhClient::new(daemon.webhook_addr().unwrap(), Some(SECRET));
    let body = json!({"action": "auto_merge_disabled", "repository": {"full_name": "acme/app"},
        "pull_request": {"number": 7, "state": "open", "merged": false, "draft": false,
            "body": "Closes #42", "auto_merge": null, "updated_at": written_at,
            "head": {"sha": head, "ref": "feat/42-a"}, "base": {"sha": base, "ref": "main"}}});
    client.ok("pull_request", "disarm-echo", body).await;
    assert_eq!(announced().await, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn activity_slo_joins_the_log_with_stored_history_of_the_requested_repo() {
    const NOW: i64 = 1_797_000_000;
    let tmp = TempDir::new().unwrap();
    let h = start_planned_repo(tmp.path(), AtomicClock::arc(NOW)).await;
    let sock = h.socket_path();
    let apply = json!({ "repo": "acme/app", "issue": 4, "draft_body": "" });
    for _ in 0..3 {
        let refused = rpc_ok(sock, "refine.apply", apply.clone()).await;
        assert_eq!(refused["action"], "refused");
    }
    let op = "observability.list_refine_attempts";
    let mut seen = std::collections::HashSet::new();
    let mut cursor = serde_json::Value::Null;
    for more in [true, true, false] {
        let mut params = json!({ "repo": "Acme/App", "limit": 1 });
        if !cursor.is_null() {
            params["cursor"] = cursor;
        }
        let page = rpc_ok(sock, op, params).await;
        assert_eq!(page["attempts"][0]["outcome"], "verifier_rejected");
        assert!(seen.insert(page["attempts"][0]["attempt_id"].to_string()));
        cursor = page["next_cursor"].clone();
        assert_eq!(cursor.is_string(), more);
    }

    for (id, repo, ago, has_rfc, product_gaps) in [
        ("a", "acme/app", 60, true, 0),
        ("b", "acme/app", 50, false, 2),
        ("c", "acme/app", 3_601, true, 5),
        ("d", "acme/web", 40, true, 7),
    ] {
        let created_at_ms = (NOW - ago) * 1_000;
        let review = json!({
            "review_id": id, "repo": repo, "source_issue": 2, "source_kind": "epic",
            "reviewed_leaves": 3, "has_rfc": has_rfc, "product_gaps": product_gaps,
            "production_items": 1, "created_at_ms": created_at_ms,
        });
        let followup = json!({
            "repo": repo, "source_issue": 2, "followup_issue": ago, "wave": 1,
            "resolution": "created", "gap_kind": "impl_escape", "leaked_stage": "refiner",
            "created_at_ms": created_at_ms,
        });
        let store = &h.core().store;
        let review = serde_json::from_value(review).unwrap();
        store.record_closure_review(review).await.unwrap();
        let followup = serde_json::from_value(followup).unwrap();
        store.record_closure_followup(followup).await.unwrap();
    }
    for (op, field, id, expected) in [
        (
            "closure_reviews",
            "reviews",
            "review_id",
            [json!("b"), json!("a"), json!("c")],
        ),
        (
            "closure_followups",
            "followups",
            "followup_issue",
            [json!(50), json!(60), json!(3_601)],
        ),
    ] {
        let mut params = json!({ "repo": "Acme/App", "limit": 1 });
        for (index, expected) in expected.iter().enumerate() {
            let page = rpc_ok(sock, &format!("observability.list_{op}"), params.clone()).await;
            assert_eq!(&page[field][0][id], expected, "{op}");
            assert_eq!(page["next_cursor"].is_string(), index < 2, "{op}");
            params["cursor"] = page["next_cursor"].clone();
        }
    }

    let line = |repo: &str, ago: i64| {
        format!(
            " INFO foremand::admission: admission evidence session=\"{repo}\" observed_unix={} eligible_issue_revisions=\"[{{}}]\" occupied_slots=0 active_lanes=0 admitted_batch=\"[5]\" in_flight_refinements=\"[4]\" hold_reason=\"none\"\n",
            NOW - ago
        )
    };
    let log = tmp.path().join("foremand.out.log");
    let lines = [
        ("acme/app", 900),
        ("acme/web", 800),
        ("acme/app", 300),
        ("acme/web", 0),
    ];
    std::fs::write(&log, lines.map(|(repo, ago)| line(repo, ago)).concat()).unwrap();
    let report = async |log: Option<&Path>| {
        let params = json!({
            "repo": "acme/app", "since": foreman_store::format_rfc3339_utc(NOW - 3_600), "slo": true,
            "admission_log": log,
        });
        rpc(sock, "activity.report", params).await
    };
    let slo = |response: RpcResponse| match response.payload {
        RpcPayload::Ok { result } => result["slo"].clone(),
        other => panic!("{other:?}"),
    };
    let measured = slo(report(Some(&log)).await);
    let field = |slo: &serde_json::Value, name: &str| slo[name].clone();
    for (name, expected) in [
        ("admission_log", json!("read")),
        ("admission_records", json!(2)),
        ("zero_active_eligible_minutes", json!(10.0)),
        ("ready_unlaunched_minutes", json!(10.0)),
        ("awaiting_refinement_minutes", json!(0.0)),
        ("all_in_session_eligible_minutes", json!(10.0)),
        ("zero_active_eligible_ratio", json!(1.0)),
        ("unknown_minutes", json!(50.0)),
        ("barrier_delay_minutes", json!(10.0)),
        ("barrier_delay_events", json!(1)),
    ] {
        assert_eq!(field(&measured, name), expected, "{name}");
    }
    assert_eq!(
        measured["refinements"]["outcomes"],
        json!({ "verifier_rejected": 3 })
    );
    let split = |gaps: u64| json!({ "reviews": 1, "reviewed_leaves": 3, "product_gaps": gaps });
    assert_eq!(
        measured["closure"],
        json!({
            "reviews": 2, "zero_gap_reviews": 1, "zero_gap_ratio": 0.5, "reviewed_leaves": 6,
            "followups": 2, "followups_by_gap_kind": { "impl_escape": 2 },
            "followups_by_leaked_stage": { "refiner": 2 },
            "with_rfc": split(0), "without_rfc": split(2),
        })
    );
    for (hold, idle, ratio, unknown) in [
        ("paused", 0.0, json!(null), 50.0),
        ("no free slot", 0.0, json!(null), 60.0),
        ("awaiting refinement", 10.0, json!(1.0), 50.0),
    ] {
        let held = lines
            .map(|(repo, ago)| line(repo, ago).replace("\"none\"", &format!("{hold:?}")))
            .concat()
            .replace("[5]", "[]");
        std::fs::write(&log, held).unwrap();
        let held = slo(report(Some(&log)).await);
        assert_eq!(
            field(&held, "all_in_session_eligible_minutes"),
            idle,
            "{hold}"
        );
        assert_eq!(field(&held, "zero_active_eligible_minutes"), idle, "{hold}");
        assert_eq!(field(&held, "ready_unlaunched_minutes"), 0.0, "{hold}");
        assert_eq!(field(&held, "awaiting_refinement_minutes"), idle, "{hold}");
        assert_eq!(field(&held, "zero_active_eligible_ratio"), ratio, "{hold}");
        assert_eq!(field(&held, "unknown_minutes"), unknown, "{hold}");
    }
    let missing = tmp.path().join("missing.log");
    for (log, status) in [
        (Some(missing.as_path()), "unreadable"),
        (Some(tmp.path()), "unreadable"),
        (None, "not_given"),
    ] {
        let unknown = slo(report(log).await);
        assert_eq!(field(&unknown, "admission_log"), status);
        for bucket in ["ready_unlaunched_minutes", "awaiting_refinement_minutes"] {
            assert_eq!(unknown.get(bucket), None, "{status}: {bucket}");
        }
        assert_eq!(field(&unknown, "zero_active_eligible_ratio"), json!(null));
        assert_eq!(field(&unknown, "unknown_minutes"), 60.0);
    }
    let relative = report(Some(Path::new("foremand.out.log"))).await;
    assert_eq!(relative.error().unwrap().code, ERR_INVALID_PARAMS);
    h.shutdown().await.unwrap();
}
