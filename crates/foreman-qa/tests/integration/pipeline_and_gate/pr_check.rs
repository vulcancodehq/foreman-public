use super::*;

#[tokio::test]
async fn single_pass_pr_check_dry_run_live_error_timeout_and_stale_head_recovery() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("pr_check.sqlite")).unwrap();
    let mock_server = MockServer::start().await;
    let github = test_github_client(&mock_server);
    let (head, cfg_commit) = ("f".repeat(40), "e".repeat(40));
    let token = SecretString::from("gh-token");

    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/99"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "head": { "sha": head } })),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": 4444 })))
        .mount(&mock_server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/app/check-runs/4444"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 4444 })))
        .mount(&mock_server)
        .await;

    let make_req = |run_id: &str, head_sha: &str, cfg_digest: &str, mode| PrCheckRequest {
        repo: "acme/app".to_owned(),
        pr: 99,
        head_sha: head_sha.to_owned(),
        check_name: "pair-pr-check".to_owned(),
        round: 1,
        run_id: run_id.to_owned(),
        config_commit: cfg_commit.clone(),
        config_digest: cfg_digest.to_owned(),
        dep_manifest_hash: Some("7".repeat(64)),
        command: vec!["pnpm".to_owned(), "test".to_owned()],
        timeout_secs: 60,
        mode,
        now_unix: 1_700_000_200,
    };

    let exec_ok = MockCapture::new(BTreeMap::new());
    let dry = run_pr_check(
        &store,
        &github,
        &token,
        &exec_ok,
        &make_req("dry-1", &head, &"d".repeat(64), PrCheckRunMode::DryRun),
    )
    .await
    .unwrap();
    assert!(matches!(dry, PrCheckOutcome::Previewed { .. }));
    assert_eq!(exec_ok.total_calls.load(Ordering::SeqCst), 0);
    assert!(
        store
            .get_pr_check("acme/app", 99, &head)
            .await
            .unwrap()
            .is_none()
    );

    let mut exec_err = MockCapture::new(BTreeMap::new());
    exec_err.fail_err = true;
    let err = run_pr_check(
        &store,
        &github,
        &token,
        &exec_err,
        &make_req("err-1", &head, &"d".repeat(64), PrCheckRunMode::Live),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, QaError::Capture(_)));
    let after_err = store
        .get_pr_check("acme/app", 99, &head)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_err.state, PrCheckState::Interrupted);
    assert!(!after_err.verified);

    let mut exec_timeout = MockCapture::new(BTreeMap::new());
    exec_timeout.timeout = true;
    let to = run_pr_check(
        &store,
        &github,
        &token,
        &exec_timeout,
        &make_req("to-1", &head, &"d".repeat(64), PrCheckRunMode::Live),
    )
    .await
    .unwrap();
    assert!(matches!(
        to,
        PrCheckOutcome::Completed {
            conclusion: PrCheckConclusion::TimedOut,
            verified: false,
            ..
        }
    ));

    let live = run_pr_check(
        &store,
        &github,
        &token,
        &exec_ok,
        &make_req("live-1", &head, &"d".repeat(64), PrCheckRunMode::Live),
    )
    .await
    .unwrap();
    assert!(matches!(
        live,
        PrCheckOutcome::Completed {
            conclusion: PrCheckConclusion::Success,
            verified: true,
            ..
        }
    ));
    assert_eq!(exec_ok.total_calls.load(Ordering::SeqCst), 1);

    let repeat_upper = run_pr_check(
        &store,
        &github,
        &token,
        &exec_ok,
        &make_req(
            "live-2",
            &"F".repeat(40),
            &"d".repeat(64),
            PrCheckRunMode::Live,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        repeat_upper,
        PrCheckOutcome::SkippedAlreadyVerified {
            existing_run_id: "live-1".to_owned()
        }
    );
    assert_eq!(exec_ok.total_calls.load(Ordering::SeqCst), 1);

    let re_run_cfg = run_pr_check(
        &store,
        &github,
        &token,
        &exec_ok,
        &make_req("live-3", &head, &"9".repeat(64), PrCheckRunMode::Live),
    )
    .await
    .unwrap();
    assert!(
        matches!(re_run_cfg, PrCheckOutcome::Completed { run_id, verified: true, .. } if run_id == "live-3")
    );
    assert_eq!(exec_ok.total_calls.load(Ordering::SeqCst), 2);

    let fail_patch_server = MockServer::start().await;
    let fail_patch_gh = test_github_client(&fail_patch_server);
    let head2 = "c".repeat(40);
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/100"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "head": { "sha": head2 } })),
        )
        .mount(&fail_patch_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": 5555 })))
        .mount(&fail_patch_server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/app/check-runs/5555"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(serde_json::json!({ "message": "boom" })),
        )
        .mount(&fail_patch_server)
        .await;
    let mut patch_req = make_req(
        "patch-fail-1",
        &head2,
        &"d".repeat(64),
        PrCheckRunMode::Live,
    );
    patch_req.pr = 100;
    assert!(
        run_pr_check(&store, &fail_patch_gh, &token, &exec_ok, &patch_req)
            .await
            .is_err()
    );
    let failed_row = store
        .get_pr_check("acme/app", 100, &head2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed_row.state, PrCheckState::Interrupted);
    assert!(!failed_row.verified);
    assert_eq!(failed_row.pub_status, PrCheckPubStatus::InProgress);

    store.shutdown().await.unwrap();
}
