use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_brokerd::test_support::{
    FakeTokenIssuer, TestBrokerHarness, test_config, test_secrets,
};
use foreman_ipc::{Clock, current_euid};
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, FrameReader, LaneAccount, LaneState,
    MAX_CONTROL_FRAME_BYTES, PeerRole, PressureLevel, RpcError, RpcPayload, RpcRequest,
    RpcResponse, WatchEvent, sha256_hex, sign_capability, write_json_frame,
};
use foreman_relayd::broker_client::{DEFAULT_BROKER_RPC_TIMEOUT, UnixBrokerClient};
use foreman_relayd::config::{RelayConfig, default_protected_branches};
use foreman_relayd::server::{RelayServer, RelayService};
use foreman_runtime::StaticPressureProbe;
use foreman_store::lanes::LaneCapability;
use foreman_store::test_support::starting_lane;
use foreman_test_support::{
    FifoRendezvous, FixedClock, SwitchPeerAuth, TestGitRepo, UID_FOUNDER, UID_RELAY, rpc_call,
    test_uid_role_map, wait_until_async,
};
use foremand::test_support::{MockTrackerClient, WhClient};
use foremand::{
    DaemonConfig, ForemandBuilder, InMemoryBrokerClient, LaneIdentityPolicy, RegisterRepoInput,
    SidecarEndpoints, UidGidIdentity,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, watch};
use uuid::Uuid;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_REPO: &str = "vulcancodehq/foreman";
const FAKE_GH_TOKEN: &str = "ghs_ForemandBrokerRelayE2eSecretToken0123456789";
const BASE_TS: i64 = 1_800_000_000;
const CFG_YAML: &str = "\
contract: 2
areas: [core]
merge:
  required_checks: [CI]
lanes:
  max_parallel: 2
  max_running: 2
";

type RecordedRpcCalls = Arc<Mutex<Vec<(String, Value)>>>;

fn spawn_recording_sidecar(
    sock: PathBuf,
    notify: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
) -> (RecordedRpcCalls, tokio::task::JoinHandle<()>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let listener = UnixListener::bind(&sock).unwrap();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => if *shutdown.borrow() { break; },
                res = listener.accept() => {
                    let Ok((mut s, _)) = res else { break };
                    let cap = Arc::clone(&cap_srv);
                    let n = Arc::clone(&notify);
                    tokio::spawn(async move {
                        let mut reader = FrameReader::new();
                        while let Ok(Some(req)) = reader
                            .read_json_frame::<RpcRequest, _>(&mut s, MAX_CONTROL_FRAME_BYTES)
                            .await
                        {
                            let op = req.op().unwrap_or("").to_owned();
                            cap.lock().unwrap().push((op, req.params.clone()));
                            n.notify_waiters();
                            let resp = RpcResponse::ok(req.id, json!({ "cancelled": true }));
                            if write_json_frame(&mut s, &resp, MAX_CONTROL_FRAME_BYTES)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            }
        }
    });
    (captured, task)
}

#[tokio::test]
async fn full_foremand_brokerd_relayd_capability_chain_lane_socket_and_conflict_cancel_e2e() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let my_uid = current_euid();
    let (stop_tx, stop_rx) = watch::channel(false);

    let gh_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {FAKE_GH_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "repository": { "issue": { "number": 1 } } }
        })))
        .mount(&gh_mock)
        .await;

    let broker_relay_sock = dir.join("broker-relay.sock");
    let clock: Arc<dyn Clock> = FixedClock::arc(BASE_TS);
    let broker_founder = TestBrokerHarness::start(
        SwitchPeerAuth::arc(UID_FOUNDER),
        Arc::clone(&clock),
        FakeTokenIssuer::static_token(FAKE_GH_TOKEN, FixedClock::new(BASE_TS + 3600).now_utc()),
        |socket| {
            let config = test_config(
                socket.with_file_name("broker-founder.sock"),
                TEST_REPO,
                None,
                test_uid_role_map(),
            )
            .unwrap();
            let secrets = test_secrets(&config, "TEST_PEM").unwrap();
            (config, secrets)
        },
    )
    .unwrap();
    let broker_founder_sock = broker_founder.socket_path().to_owned();
    let broker_relay = TestBrokerHarness::bind(
        &broker_relay_sock,
        broker_founder.service().clone(),
        SwitchPeerAuth::arc(UID_RELAY),
    )
    .unwrap();

    let relay_sock = dir.join("relay.sock");
    let mut relay_uids = foreman_relayd::peer::UidRoleMap::new();
    relay_uids.insert(my_uid, PeerRole::LanePrimary).unwrap();
    let relay_cfg = RelayConfig {
        socket_path: relay_sock.clone(),
        broker_socket_path: broker_relay_sock.clone(),
        expected_broker_uid: Some(my_uid),
        api_base_url: gh_mock.uri().parse().unwrap(),
        gh_bin: None,
        uid_map: relay_uids,
        protected_branches: default_protected_branches(),
        verify_revocation_with_broker: true,
        workflows: Default::default(),
    }
    .validate()
    .unwrap();
    let relay_broker = Arc::new(UnixBrokerClient::with_options(
        &broker_relay_sock,
        DEFAULT_BROKER_RPC_TIMEOUT,
        Some(my_uid),
    ));
    let relay_svc =
        Arc::new(RelayService::new(relay_cfg, None, relay_broker, Arc::clone(&clock)).unwrap());
    relay_svc.sync_from_broker().await.unwrap();
    let relay_srv = RelayServer::bind_os(&relay_sock, relay_svc, 0o600).unwrap();
    let r_rx = stop_rx.clone();
    let r_handle = tokio::spawn(async move {
        let _ = relay_srv.serve(r_rx).await;
    });

    let reviewer_sock = dir.join("reviewer.sock");
    let qa_founder_sock = dir.join("qa-founder.sock");
    let diag_sock = dir.join("diag.sock");
    let cancel_notify = Arc::new(Notify::new());
    let (rev_calls, rev_task) = spawn_recording_sidecar(
        reviewer_sock.clone(),
        Arc::clone(&cancel_notify),
        stop_rx.clone(),
    );
    let (qa_calls, qa_task) = spawn_recording_sidecar(
        qa_founder_sock.clone(),
        Arc::clone(&cancel_notify),
        stop_rx.clone(),
    );
    let (diag_calls, diag_task) = spawn_recording_sidecar(
        diag_sock.clone(),
        Arc::clone(&cancel_notify),
        stop_rx.clone(),
    );

    let (git_repo, base_sha, pr88_head) = TestGitRepo::with_pr_branch(
        "vulcancodehq",
        "foreman",
        "pr-88",
        &[("shared.txt", b"base\n")],
        &[("shared.txt", b"pr-88-change\n")],
    );
    let new_main_sha = git_repo.commit_on_branch(
        "main",
        "shared.txt",
        b"main-conflicting-change\n",
        "main conflict",
    );

    let state = dir.join("foremand-state");
    let p = |sub: &str| state.join(sub).display().to_string();
    let lane_sock = state.join("run/foremand-lane.sock");
    let cfg_yaml = format!(
        "socket_path: {}\nlane_socket_path: {}\ndb_path: {}\nmirrors_root: {}\nbases_root: {}\n\
         workspaces_root: {}\ntrash_root: {}\nbroker_socket_path: {}\nexpected_broker_uid: {}\n\
         webhook:\n  bind_addr: \"127.0.0.1:0\"\n  secret: \"e2e-webhook-secret\"\n\
         lane_identity: {{ mode: unsafe_current_user_for_tests }}\n\
         workspace_provisioning: empty_dir_for_tests\n\
         stop_running_lanes_on_shutdown: true\n",
        p("control/foremand.sock"),
        lane_sock.display(),
        p("control/state.db"),
        p("mirrors"),
        p("bases"),
        p("workspaces"),
        p("trash"),
        broker_founder_sock.display(),
        my_uid,
    );
    let mut cfg = DaemonConfig::from_yaml_str(&cfg_yaml).unwrap();
    cfg.lane_logs_dir = dir.join("logs");
    let endpoints = SidecarEndpoints {
        broker: broker_founder_sock.clone(),
        relay: relay_sock.clone(),
        reviewer: reviewer_sock.clone(),
        qa_lane: dir.join("unused-qa-lane.sock"),
        qa_founder: qa_founder_sock.clone(),
        diag: diag_sock.clone(),
    };
    let daemon = ForemandBuilder::new(cfg)
        .with_clock(Arc::clone(&clock))
        .with_sidecar_endpoints(endpoints)
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_webhook_enabled(true)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .assume_no_workflow_changes()
        .start()
        .await
        .unwrap();
    let founder_sock = daemon.socket_path().to_path_buf();
    let wh = WhClient::new(daemon.webhook_addr().unwrap(), Some("e2e-webhook-secret"));

    let qa_tables: i64 = daemon
        .core()
        .store
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('qa_runs', 'pr_checks')",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(
        qa_tables, 0,
        "foremand state.db must not contain unused QA tables"
    );

    // Register repo with our local upstream bare repo so ConflictOracle can mirror & merge-tree.
    daemon
        .core()
        .register_repo(RegisterRepoInput {
            repo: TEST_REPO.into(),
            checkout_path: Some(git_repo.origin_url().to_owned()),
            default_branch: Some("main".into()),
            default_sha: Some(base_sha.clone()),
            config_yaml: Some(CFG_YAML.into()),
            config_sha: None,
        })
        .await
        .unwrap();

    // Seed ready issue #1 via real webhook.
    let today = clock.now_utc().format("%Y-%m-%dT00:00:00Z").to_string();
    let issue_body = format!(
        "## Goal\nShip E2E.\n\n## Done when\n- [ ] Works.\n\n## Out of scope\nNone.\n\n\
         ## Choices made\nDirect.\n\n## Foreman\n```yaml\nlane:\n  base: {base_sha}\n  \
         refreshed_at: {today}\n  touches: [src/e2e.rs]\n```\n"
    );
    wh.ok(
        "issues",
        &Uuid::new_v4().to_string(),
        json!({
            "action": "opened",
            "repository": { "full_name": TEST_REPO },
            "issue": {
                "number": 1,
                "state": "open",
                "title": "Issue #1",
                "body": issue_body,
                "labels": [
                    { "name": "area: core" },
                    { "name": "priority: p1" },
                    { "name": "spec: ready" }
                ],
                "milestone": { "title": "v1" },
                "type": { "name": "Task" },
                "updated_at": today,
            }
        }),
    )
    .await;

    // Stream the exported env lines over FifoRendezvous (zero spin, zero sleep).
    let env_fifo = FifoRendezvous::open(dir.join("lane-env.fifo")).unwrap();
    let script = format!(
        "printf '%s\\n%s\\n%s\\n' \"$FOREMAN_LANE_CAP\" \"$FOREMAN_DAEMON_UID\" \"$FOREMAN_SOCKET\" > '{}' && exec sleep 60",
        env_fifo.path().display()
    );
    let launch_resp = rpc_call(
        &founder_sock,
        "launch",
        json!({
            "repo": TEST_REPO,
            "issues": [1],
            "command": "/bin/sh",
            "args": ["-c", script],
        }),
    )
    .await;
    assert!(launch_resp.is_ok(), "launch failed: {launch_resp:?}");
    let launched = &launch_resp.result().unwrap()["launched"][0];
    let attempt_id = launched["attempt_id"].as_str().unwrap().to_owned();
    let workspace_path = PathBuf::from(launched["workspace_path"].as_str().unwrap());
    assert!(workspace_path.exists());

    let lines = env_fifo
        .read_lines_async(3, Duration::from_secs(5))
        .await
        .expect("timed out reading lane env from FIFO");
    let (lane_cap, injected_uid, injected_sock) =
        (lines[0].clone(), lines[1].clone(), lines[2].clone());
    assert!(!lane_cap.is_empty());
    assert_eq!(injected_uid, my_uid.to_string());
    assert_eq!(injected_sock, lane_sock.display().to_string());

    let query = json!({
        "capability": lane_cap,
        "repo": TEST_REPO,
        "issue": 1,
        "attempt_id": attempt_id,
        "query": r#"query { repository(owner: "vulcancodehq", name: "foreman") { issue(number: 1) { number } } }"#,
    });
    let response = rpc_call(&relay_sock, "relay.graphql", query.clone()).await;
    let result = response.result().expect("relay.graphql must succeed");
    assert_eq!(result["status"], 200);
    assert_eq!(result["body"]["data"]["repository"]["issue"]["number"], 1);

    let ping = rpc_call(&lane_sock, "ping", json!({})).await;
    assert_eq!(ping.result().unwrap()["role"], json!("lane"));

    // Minimal repo-scoped status succeeds for bound repo, rejects other repo.
    let st_ok = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": lane_cap, "repo": TEST_REPO }),
    )
    .await;
    assert!(st_ok.is_ok(), "lane status failed: {st_ok:?}");
    assert_eq!(st_ok.result().unwrap()["repo"], json!(TEST_REPO));
    assert!(st_ok.result().unwrap()["event_cursor"].is_u64());

    let st_wrong_repo = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": lane_cap, "repo": "other/repo" }),
    )
    .await;
    assert_eq!(
        st_wrong_repo.error().map(|e: &RpcError| e.code.as_str()),
        Some("forbidden")
    );

    let sub_wrong_repo = rpc_call(
        &lane_sock,
        "events.subscribe",
        json!({ "capability": lane_cap, "repo": "other/repo" }),
    )
    .await;
    assert_eq!(
        sub_wrong_repo.error().map(|e: &RpcError| e.code.as_str()),
        Some("forbidden")
    );

    // Founder-only ops are hard-refused on foremand-lane.sock.
    for forbidden_op in [
        "launch",
        "stop",
        "bootstrap",
        "plan",
        "notify",
        "repo.register",
        "verify",
    ] {
        let res = rpc_call(&lane_sock, forbidden_op, json!({})).await;
        assert_eq!(
            res.error().map(|e: &RpcError| e.code.as_str()),
            Some("forbidden"),
            "op {forbidden_op} must be forbidden on foremand-lane.sock"
        );
    }

    // lane.park_armed with wrong issue or wrong attempt_id is hard-refused.
    let wrong_issue = rpc_call(
        &lane_sock,
        "lane.park_armed",
        json!({ "capability": lane_cap, "repo": TEST_REPO, "issue": 999, "pr_number": 77 }),
    )
    .await;
    assert_eq!(
        wrong_issue.error().map(|e: &RpcError| e.code.as_str()),
        Some("forbidden")
    );
    let wrong_attempt = rpc_call(
        &lane_sock,
        "lane.park_armed",
        json!({ "capability": lane_cap, "attempt_id": Uuid::new_v4().to_string(), "pr_number": 77 }),
    )
    .await;
    assert_eq!(
        wrong_attempt.error().map(|e: &RpcError| e.code.as_str()),
        Some("forbidden")
    );

    let park_ok = rpc_call(
        &lane_sock,
        "lane.park_armed",
        json!({ "capability": lane_cap, "attempt_id": attempt_id, "pr_number": 77 }),
    )
    .await;
    assert!(park_ok.is_ok(), "lane.park_armed failed: {park_ok:?}");
    assert_eq!(park_ok.result().unwrap()["state"], json!("parked_armed"));
    assert_eq!(park_ok.result().unwrap()["pr_number"], json!(77));

    let relay_revoked = rpc_call(&relay_sock, "relay.graphql", query).await;
    assert_eq!(
        relay_revoked.error().map(|e: &RpcError| e.code.as_str()),
        Some("capability_revoked"),
        "expected capability_revoked from real RelayServer, got {relay_revoked:?}"
    );
    let lane_revoked = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": lane_cap, "repo": TEST_REPO }),
    )
    .await;
    assert_eq!(
        lane_revoked.error().map(|e: &RpcError| e.code.as_str()),
        Some("forbidden")
    );

    let mut events_rx = daemon.core().subscribe_events();
    wh.ok(
        "pull_request",
        &Uuid::new_v4().to_string(),
        json!({
            "action": "closed",
            "repository": { "full_name": TEST_REPO },
            "pull_request": {
                "number": 77,
                "state": "closed",
                "merged": false,
                "draft": false,
                "title": "Closed unmerged PR",
                "body": "Closes #1",
                "head": { "sha": base_sha, "ref": "feat/1" },
                "base": { "ref": "main" },
                "updated_at": today,
            }
        }),
    )
    .await;

    let lane_after_close = daemon
        .core()
        .store
        .get_lane(&attempt_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lane_after_close.state, LaneState::Retired);
    assert!(
        !workspace_path.exists(),
        "workspace should be reclaimed on unmerged PR close"
    );

    let mut saw_pr_closed = false;
    while let Ok(ev) = events_rx.try_recv() {
        if matches!(ev.event, WatchEvent::PrClosed { pr_number: 77, .. }) {
            saw_pr_closed = true;
            break;
        }
    }
    assert!(saw_pr_closed, "expected WatchEvent::PrClosed for PR #77");

    wh.ok(
        "pull_request",
        &Uuid::new_v4().to_string(),
        json!({
            "action": "opened",
            "repository": { "full_name": TEST_REPO },
            "pull_request": {
                "number": 88,
                "state": "open",
                "merged": false,
                "draft": false,
                "title": "Conflicting PR #88",
                "body": "",
                "head": { "sha": pr88_head, "ref": "pr-88" },
                "base": { "ref": "main", "sha": base_sha },
                "updated_at": today,
            }
        }),
    )
    .await;

    // Update default_sha to new_main_sha and trigger merged pull_request.closed webhook on another PR (#89).
    daemon
        .core()
        .update_repo_default_sha(TEST_REPO, &new_main_sha)
        .await
        .unwrap();
    wh.ok(
        "pull_request",
        &Uuid::new_v4().to_string(),
        json!({
            "action": "closed",
            "repository": { "full_name": TEST_REPO },
            "pull_request": {
                "number": 89,
                "state": "closed",
                "merged": true,
                "merge_commit_sha": new_main_sha,
                "draft": false,
                "title": "Merged PR causing conflict on #88",
                "body": "",
                "head": { "sha": new_main_sha, "ref": "feat/89" },
                "base": { "ref": "main" },
                "updated_at": today,
            }
        }),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notified = cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let ready = !rev_calls.lock().unwrap().is_empty()
                && !qa_calls.lock().unwrap().is_empty()
                && !diag_calls.lock().unwrap().is_empty();
            if ready {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("timed out waiting for sidecar cancel RPCs");

    let expected_params = json!({
        "repo": TEST_REPO,
        "pr": 88,
        "reason": "merge_conflict",
    });
    assert_eq!(
        *rev_calls.lock().unwrap(),
        vec![("reviewer.cancel".to_owned(), expected_params.clone())]
    );
    assert_eq!(
        *qa_calls.lock().unwrap(),
        vec![("qa.cancel".to_owned(), expected_params.clone())]
    );
    assert_eq!(
        *diag_calls.lock().unwrap(),
        vec![("diag.cancel".to_owned(), expected_params)]
    );

    // Clean teardown.
    daemon.shutdown().await.unwrap();
    let _ = stop_tx.send(true);
    let _ = tokio::join!(r_handle, rev_task, qa_task, diag_task);
    broker_relay.shutdown().await.unwrap();
    broker_founder.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_status_and_subscription_share_the_bound_repo_cursor()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let repo = "acme/app";
    let lane_sock = tmp.path().join("run/foremand-lane.sock");
    let mut cfg = DaemonConfig::in_dir(tmp.path());
    cfg.lane_socket_path = Some(lane_sock.clone());
    let identity = |uid| UidGidIdentity {
        uid,
        gid: uid,
        supplementary_gids: Vec::new(),
    };
    cfg.lane_identity = LaneIdentityPolicy::DropUidGid {
        primary: identity(3001),
        routed: identity(3002),
    };
    let auth = Arc::new(SwitchPeerAuth::new(current_euid()));
    let secret = CapabilitySecret::new([0x42; 32]);
    let daemon = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_authenticator(auth.clone())
        .with_clock(FixedClock::arc(BASE_TS))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .start()
        .await?;
    let core = daemon.core();
    let (attempt_id, cap_id) = (Uuid::new_v4(), Uuid::new_v4());
    core.store
        .upsert_repo(foreman_store::test_support::make_repo(repo))
        .await?;
    let exp_unix = BASE_TS + 3600;
    let token = sign_capability(
        &secret,
        &CapClaims {
            cap_id,
            aud: CapabilityAudience::Relay,
            repo: repo.to_owned(),
            issue: 7,
            attempt_id,
            account: LaneAccount::Primary,
            exp_unix,
            workflow_grants: Vec::new(),
        },
    )?;
    core.store
        .insert_lane(foreman_store::LaneRecord {
            state: LaneState::Running,
            pid: Some(std::process::id()),
            capability_id: Some(cap_id.to_string()),
            token_sha256: Some(sha256_hex(token.as_bytes())),
            token_exp_unix: Some(exp_unix),
            ..starting_lane(&attempt_id.to_string(), repo, 7, 1)
        })
        .await?;
    auth.set_uid(3001);
    for (name, issue) in [(repo, 7), ("acme/other", 8)] {
        core.emit_event(WatchEvent::LaneStarted {
            repo: name.to_owned(),
            issue,
            attempt_id,
            account: LaneAccount::Primary,
            ts_unix: BASE_TS,
        })
        .await?;
    }
    let status = rpc_call(&lane_sock, "status", json!({"capability": token})).await;
    assert_eq!(status.result().map(|r| &r["event_cursor"]), Some(&json!(1)));
    core.emit_event(WatchEvent::RateLimitAlert {
        resource: "core".to_owned(),
        remaining: 1,
        reset_unix: BASE_TS + 60,
        ts_unix: BASE_TS,
    })
    .await?;
    let status = rpc_call(&lane_sock, "status", json!({"capability": token})).await;
    assert_eq!(status.result().map(|r| &r["event_cursor"]), Some(&json!(3)));
    assert_lane_replay(&lane_sock, &token, repo).await?;
    assert_pr_status_scoped_to_lane(&core.store, &lane_sock, &token, &attempt_id.to_string())
        .await?;
    daemon.shutdown().await?;
    Ok(())
}

async fn assert_pr_status_scoped_to_lane(
    store: &foreman_store::Store,
    lane_sock: &Path,
    token: &str,
    attempt_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let head = "a".repeat(40);
    let checks = json!([
        { "name": "lint", "state": "FAILURE" },
        { "name": "lint", "state": "FAILURE" },
        { "name": "unit", "state": "SUCCESS" },
    ]);
    store
        .upsert_pull(foreman_store::PullRecord {
            checks_json: checks.to_string(),
            ..foreman_store::test_support::make_pull("acme/app", 70, &head, "b")
        })
        .await?;
    let read = async |repo: &str, pr: u64| {
        let params = json!({ "capability": token, "repo": repo, "pr": pr });
        rpc_call(lane_sock, "pr.status", params).await
    };
    let found = read("acme/app", 70).await;
    assert_eq!(
        found.result(),
        Some(&json!({
            "found": true, "repo": "acme/app", "pr": 70, "state": "open", "head_sha": head,
            "gates": [{
                "gate_id": "check:lint", "check_name": "lint", "head_sha": head,
                "state": "failed", "lacks": [], "artifacts_url": null,
            }],
            "event_cursor": 3,
        }))
    );
    let missing = json!({ "found": false, "repo": "acme/app", "pr": 71, "event_cursor": 3 });
    assert_eq!(read("acme/app", 71).await.result(), Some(&missing));
    for (checks_json, readable) in [("[]", true), ("", false), (" ", false), ("{", false)] {
        store
            .upsert_pull(foreman_store::PullRecord {
                checks_json: checks_json.into(),
                ..foreman_store::test_support::make_pull("acme/app", 72, &head, "b")
            })
            .await?;
        let status = read("acme/app", 72).await;
        assert_eq!(status.is_ok(), readable, "checks_json {checks_json:?}");
    }
    for (config_yaml, readable) in [
        (CFG_YAML, true),
        (
            "contract: 2\nareas: [core]\nmerge:\n  required_checks: []\n",
            false,
        ),
        ("contract: 1\nareas: [core]\n", false),
        ("merge: [", false),
        ("", true),
    ] {
        store
            .update_repo_config("acme/app", config_yaml, "config-sha")
            .await?;
        let statuses = [read("acme/app", 70).await, read("acme/app", 71).await];
        assert_eq!(
            statuses.map(|status| status.is_ok()),
            [readable; 2],
            "stored and missing PR, config_yaml {config_yaml:?}"
        );
    }
    store.clear_repo_config("acme/app", "config-sha").await?;

    assert!(store.bind_armed_lane_pr(attempt_id, 70).await?);
    assert!(read("acme/app", 70).await.is_ok());
    for (repo, pr) in [("acme/app", 71), ("acme/other", 70)] {
        let refused = read(repo, pr).await;
        assert_eq!(
            refused.error().map(|e| e.code.as_str()),
            Some("forbidden"),
            "{repo}#{pr}"
        );
    }
    let uncapped = json!({ "repo": "acme/app", "pr": 70 });
    assert!(!rpc_call(lane_sock, "pr.status", uncapped).await.is_ok());
    Ok(())
}

async fn assert_lane_replay(
    socket: &Path,
    token: &str,
    repo: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(socket).await?;
    let request = RpcRequest::new(
        "events.subscribe",
        json!({"capability": token, "batch_window_ms": 0}),
    );
    write_json_frame(&mut stream, &request, MAX_CONTROL_FRAME_BYTES).await?;
    let mut reader = FrameReader::new();
    for (seq, event_repo) in [(1, repo), (3, "_global")] {
        let frame: RpcResponse = reader
            .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .await?
            .ok_or("lane subscriber disconnected")?;
        assert!(
            matches!(frame.payload, RpcPayload::StreamChunk { result } if result["seq"] == seq && result["repo"] == event_repo)
        );
    }
    let finish: RpcResponse = reader
        .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
        .await?
        .ok_or("lane subscriber disconnected")?;
    assert!(matches!(finish.payload, RpcPayload::StreamDone { result } if result["sent"] == 2));
    Ok(())
}

#[tokio::test]
async fn lane_socket_enforces_uid_account_binding_state_reattach_and_stream_revocation() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();

    // Config validation rejects lane_socket_path inside 0700 control dir or workspaces dir.
    let mut bad_cfg = DaemonConfig::in_dir(dir);
    bad_cfg.lane_socket_path = Some(dir.join("control/foremand-lane.sock"));
    assert!(
        bad_cfg.validate().is_err(),
        "lane_socket_path inside control/ must be rejected"
    );
    bad_cfg.lane_socket_path = Some(dir.join("workspaces/foremand-lane.sock"));
    assert!(
        bad_cfg.validate().is_err(),
        "lane_socket_path inside workspaces/ must be rejected"
    );

    const UID_PRIMARY: u32 = 3001;
    const UID_ROUTED: u32 = 3002;
    const UID_UNAUTH: u32 = 3999;

    let auth = Arc::new(SwitchPeerAuth::new(current_euid()));
    let secret = CapabilitySecret::new([0x42u8; 32]);
    let lane_sock = dir.join("run/foremand-lane.sock");
    let mut cfg = DaemonConfig::in_dir(dir);
    cfg.lane_socket_path = Some(lane_sock.clone());
    cfg.lane_identity = LaneIdentityPolicy::DropUidGid {
        primary: UidGidIdentity {
            uid: UID_PRIMARY,
            gid: UID_PRIMARY,
            supplementary_gids: vec![],
        },
        routed: UidGidIdentity {
            uid: UID_ROUTED,
            gid: UID_ROUTED,
            supplementary_gids: vec![],
        },
    };
    cfg.stop_running_lanes_on_shutdown = true;

    let clock: Arc<dyn Clock> = FixedClock::arc(BASE_TS);
    let daemon = ForemandBuilder::new(cfg)
        .with_clock(Arc::clone(&clock))
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(Arc::clone(
            &clock,
        ))))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Normal,
        )))
        .with_authenticator(auth.clone())
        .start()
        .await
        .unwrap();

    daemon
        .core()
        .register_repo(RegisterRepoInput {
            repo: TEST_REPO.into(),
            checkout_path: None,
            default_branch: Some("main".into()),
            default_sha: Some("a".repeat(40)),
            config_yaml: Some(CFG_YAML.into()),
            config_sha: None,
        })
        .await
        .unwrap();

    let attempt_id = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let now = BASE_TS;
    let token = sign_capability(
        &secret,
        &CapClaims {
            cap_id,
            aud: CapabilityAudience::Relay,
            repo: TEST_REPO.to_owned(),
            issue: 7,
            attempt_id,
            account: LaneAccount::Primary,
            exp_unix: now + 3600,
            workflow_grants: Vec::new(),
        },
    )
    .unwrap();
    daemon
        .core()
        .store
        .insert_lane(foreman_store::LaneRecord {
            route: "default".into(),
            state: LaneState::Running,
            pid: Some(std::process::id()),
            start_time_ns: Some(1),
            port_base: Some(50_000),
            workspace_path: None,
            capability_id: Some(cap_id.to_string()),
            token_sha256: Some(sha256_hex(token.as_bytes())),
            token_exp_unix: Some(now + 3600),
            started_at: now,
            ..starting_lane(&attempt_id.to_string(), TEST_REPO, 7, 1)
        })
        .await
        .unwrap();

    auth.set_uid(UID_UNAUTH);
    {
        let mut s = UnixStream::connect(&lane_sock).await.unwrap();
        let _ = write_json_frame(
            &mut s,
            &RpcRequest::new("ping", json!({})),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await;
        let mut reader = FrameReader::new();
        let frame = tokio::time::timeout(
            Duration::from_secs(3),
            reader.read_json_frame::<RpcResponse, _>(&mut s, MAX_CONTROL_FRAME_BYTES),
        )
        .await
        .expect("unauthorized peer should be closed promptly");
        match frame {
            Ok(None) | Err(_) => {}
            Ok(Some(resp)) => assert_eq!(
                resp.error().map(|e| e.code.as_str()),
                Some("forbidden"),
                "expected EOF or forbidden for unauthorized UID"
            ),
        }
    }

    for uid in [UID_PRIMARY, UID_ROUTED] {
        auth.set_uid(uid);
        for op in [
            "observability.list_generations",
            "observability.lane_detail",
        ] {
            let params = json!({ "capability": token, "attempt_id": attempt_id });
            let refused = rpc_call(&lane_sock, op, params).await;
            assert_eq!(
                refused.error().map(|e| e.code.as_str()),
                Some("forbidden"),
                "{op} as UID {uid}"
            );
        }
    }

    auth.set_uid(UID_ROUTED);
    let cross = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": token, "repo": TEST_REPO }),
    )
    .await;
    assert_eq!(
        cross.error().map(|e| e.code.as_str()),
        Some("forbidden"),
        "Routed UID must not use Primary capability: {cross:?}"
    );

    auth.set_uid(UID_PRIMARY);
    let ok_reattach = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": token, "repo": TEST_REPO }),
    )
    .await;
    assert!(
        ok_reattach.is_ok(),
        "surviving lane should authenticate by its stored digest: {ok_reattach:?}"
    );

    let mut sub_stream = UnixStream::connect(&lane_sock).await.unwrap();
    write_json_frame(
        &mut sub_stream,
        &RpcRequest::new(
            "events.subscribe",
            json!({ "capability": token, "repo": TEST_REPO, "max_wait_secs": 3600, "batch_window_ms": 250 }),
        ),
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    wait_until_async(Duration::from_secs(3), || async {
        (daemon.core().event_subscriber_count() > 0).then_some(())
    })
    .await
    .expect("timed out waiting for lane subscription");
    daemon
        .core()
        .unregister_capability(cap_id, Some(now + 3600));
    let mut reader = FrameReader::new();
    let done_frame = tokio::time::timeout(
        Duration::from_secs(3),
        reader.read_json_frame::<RpcResponse, _>(&mut sub_stream, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("revoked lane stream must terminate promptly")
    .unwrap()
    .expect("expected StreamDone frame");
    assert!(matches!(
        done_frame.payload,
        RpcPayload::StreamDone { ref result } if result["reason"] == json!("capability_revoked")
    ));

    let after_revoke = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": token, "repo": TEST_REPO }),
    )
    .await;
    assert_eq!(
        after_revoke.error().map(|e| e.code.as_str()),
        Some("forbidden")
    );

    let cap2 = Uuid::new_v4();
    let token2 = sign_capability(
        &secret,
        &CapClaims {
            cap_id: cap2,
            aud: CapabilityAudience::Relay,
            repo: TEST_REPO.to_owned(),
            issue: 7,
            attempt_id,
            account: LaneAccount::Primary,
            exp_unix: now + 3600,
            workflow_grants: Vec::new(),
        },
    )
    .unwrap();
    daemon
        .core()
        .store
        .transition_lane(
            &attempt_id.to_string(),
            foreman_store::LaneTransition::ParkedArmed {
                pr_number: Some(99),
            },
        )
        .await
        .unwrap();
    daemon
        .core()
        .store
        .update_lane_capability(
            &attempt_id.to_string(),
            foreman_store::lanes::LaneBindingUpdate {
                capability: foreman_store::lanes::FieldUpdate::Set(LaneCapability::of_token(
                    cap2.to_string(),
                    &token2,
                    now + 3600,
                )),
                port_base: foreman_store::lanes::FieldUpdate::Keep,
            },
        )
        .await
        .unwrap();
    let parked_reject = rpc_call(
        &lane_sock,
        "status",
        json!({ "capability": token2, "repo": TEST_REPO }),
    )
    .await;
    assert_eq!(
        parked_reject.error().map(|e| e.code.as_str()),
        Some("forbidden"),
        "ParkedArmed lane must not authenticate on foremand-lane.sock"
    );

    daemon.shutdown().await.unwrap();
}
