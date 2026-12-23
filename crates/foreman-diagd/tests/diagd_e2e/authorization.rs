use super::*;

#[tokio::test]
async fn peer_auth_matrix_allows_only_founder_and_qa_fail_closed() {
    use PeerRole as R;
    assert!(is_peer_role_allowed(Some(R::Founder)) && is_peer_role_allowed(Some(R::Qa)));
    for r in [
        Some(R::LanePrimary),
        Some(R::LaneRouted),
        Some(R::Reviewer),
        Some(R::Relay),
        Some(R::Broker),
        Some(R::Diagnostic),
        None,
    ] {
        assert!(!is_peer_role_allowed(r));
    }
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 2);
    let direct = env
        .svc
        .handle_request(
            PeerCredentials {
                uid: UID_LANE_PRIMARY,
                gid: 0,
                pid: None,
            },
            RpcRequest::new("diag.ping", json!({})),
        )
        .await;
    assert_eq!(err_code(direct).as_deref(), Some(ERR_FORBIDDEN));

    for u in [UID_FOUNDER, UID_QA] {
        env.auth.set_uid(u);
        let p: PingResponse = rpc_ok(&env.sock, "diag.ping", json!({})).await;
        assert_eq!((p.status.as_str(), p.warm_browser), ("ok", false));
        assert!(p.restart_supported);
        assert_eq!(p.mirror_root, env.tmp.path().canonicalize().unwrap());
    }
    for (op, params) in [
        ("diag.watch_events", json!({})),
        ("diag.sync_mirror", json!("malformed")),
        ("diag.restart", json!({})),
    ] {
        assert_eq!(
            err_code(rpc(&env.sock, op, params).await).as_deref(),
            Some(ERR_FORBIDDEN)
        );
    }
    for params in [
        json!({"configured": "malformed"}),
        json!({"job_id": "foremand-pr-check-peer-test"}),
        json!({
            "repo": "acme/app", "pr": 1, "commit_sha": "a".repeat(40),
            "job_id": "foremand-pr-check-peer-test",
            "configured": {"config_commit": "b".repeat(40), "setup": "none", "commands": [["true"]], "budget_minutes": 60},
        }),
    ] {
        let response = rpc(&env.sock, "diag.pr_check", params).await;
        assert_eq!(err_code(response).as_deref(), Some(ERR_FORBIDDEN));
    }
    let response = rpc(
        &env.sock,
        "diag.cancel",
        json!({"job_id": "foremand-pr-check-peer-test"}),
    )
    .await;
    assert_eq!(err_code(response).as_deref(), Some(ERR_FORBIDDEN));
    env.auth.set_uid(UID_FOUNDER);
    let observations: Vec<Value> = rpc_ok(&env.sock, "diag.watch_events", json!({})).await;
    assert!(observations.is_empty());
    for (op, params, code) in [
        (
            "diag.ping",
            json!({"mirror_path": "/etc"}),
            ERR_FORBIDDEN_OVERRIDE,
        ),
        (
            "diag.replay",
            json!({"playwright_package_path": "/opt/playwright"}),
            ERR_FORBIDDEN_OVERRIDE,
        ),
        (
            "diag.replay",
            json!({"playwright_browsers_path": "/opt/browser-cache"}),
            ERR_FORBIDDEN_OVERRIDE,
        ),
        ("diag.status", json!({"job_id": "unknown"}), ERR_UNKNOWN_OP),
        ("diag.restart", json!({"force": true}), ERR_INVALID_PARAMS),
    ] {
        assert_eq!(
            err_code(rpc(&env.sock, op, params).await).as_deref(),
            Some(code)
        );
    }

    for u in [
        UID_LANE_PRIMARY,
        UID_LANE_ROUTED,
        UID_REVIEWER,
        UID_RELAY,
        UID_BROKER,
        UID_DIAGNOSTIC,
        UID_UNKNOWN,
    ] {
        env.auth.set_uid(u);
        assert_dropped(&env.sock).await;
    }
    env.stop().await;
}

#[tokio::test]
async fn a_founder_restart_acknowledges_drains_and_exits() {
    let browser = Arc::new(MockBrowser::default());
    let env = TestEnv::start(browser.clone(), UID_FOUNDER, 4, 2);
    let ack: Value = rpc_ok(&env.sock, "diag.restart", Value::Null).await;
    assert_eq!(ack, json!({"ok": true, "pid": std::process::id()}));
    env.handle.await.unwrap().unwrap();
    assert!(!env.sock.exists());
    assert!(browser.st.lock().unwrap().shut_down);
}

#[tokio::test]
async fn qa_repo_pr_cancel_leaves_configured_job_running_and_private() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 1);
        let repo = RepoFixture::new("acme/configured-checks");
        let head = repo.commit(&[("README.md", "fixture\n")], "fixture");
        repo.sync(env.ws.mirrors()).await;
        let gate_path = env.tmp.path().join("child.sock");
        let gate = tokio::net::UnixListener::bind(&gate_path).unwrap();
        let diag_socket = env.sock.clone();
        let mut job = tokio::spawn(async move {
            rpc_ok::<PrCheckResponse>(&diag_socket, "diag.pr_check", json!({
                "repo": repo.slug.as_str(), "pr": 1, "commit_sha": head,
                "job_id": "foremand-pr-check-peer-test",
                "configured": {"config_commit": head, "setup": "none", "budget_minutes": 1,
                    "commands": [["node", "-e", "const gate = require('node:net').createConnection(process.argv[1]); gate.once('data', () => gate.end());", gate_path]]},
            })).await
        });
        let (mut child, _) = tokio::select! {
            child = gate.accept() => child.unwrap(),
            response = &mut job => panic!("diagnostic job finished before opening its gate: {response:?}"),
        };
        env.auth.set_uid(UID_QA);
        let reply: Value = rpc_ok(&env.sock, "diag.cancel", json!({"repo": "acme/configured-checks", "pr": 1})).await;
        assert_eq!(reply["cancelled"], false);
        assert_eq!(reply["cancelled_jobs"], json!([]));
        child.write_all(b"release").await.unwrap();
        child.shutdown().await.unwrap();
        assert_eq!(job.await.unwrap().exit_code, 0);
        env.stop().await;
    }).await.unwrap();
}

#[test]
fn privilege_untrusted_dir_and_explicit_missing_config_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let bad_dir = tmp.path().join("world-writable");
    fs::create_dir(&bad_dir).unwrap();
    fs::set_permissions(&bad_dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        open_trusted_dir_chain(&bad_dir, Some(foreman_ipc::current_euid())),
        Err(IpcError::UnsafePath { .. })
    ));
    let missing = tmp.path().join("does-not-exist.json");
    let res = DiagConfig::load_production(Some(&missing), tmp.path());
    assert!(matches!(
        res,
        Err(DiagConfigError::Io(_, _) | DiagConfigError::UnsafePath(_, _))
    ));
}
