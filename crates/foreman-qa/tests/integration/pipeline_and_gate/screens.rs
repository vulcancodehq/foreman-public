use super::*;
use foreman_store::QaBaselineQuery;

#[tokio::test]
async fn six_screen_pipeline_reuses_main_baselines_and_invokes_vision_only_on_two_changed() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("pipeline.sqlite")).unwrap();
    let mock_server = MockServer::start().await;
    let github = Arc::new(test_github_client(&mock_server));

    let (head_sha, base_sha, dep_hash, policy_digest) = (
        "a".repeat(40),
        "b".repeat(40),
        "1".repeat(64),
        "9".repeat(64),
    );
    let commit_ev = "d".repeat(40);
    let ids = AppIdentities {
        qa_app_id: 101,
        reviewer_app_id: 202,
        foreman_app_id: 303,
    };
    let base_png = make_png(64, 64, [240, 240, 240, 255], None);
    let changed_png = make_png(
        64,
        64,
        [240, 240, 240, 255],
        Some((
            PixelBox {
                x: 8,
                y: 8,
                width: 16,
                height: 16,
            },
            [15, 25, 220, 255],
        )),
    );

    let mut screens = Vec::new();
    let mut capture_map = BTreeMap::new();
    let mut dir_files = Vec::new();
    let mut obligations = Vec::new();

    for i in 0..6usize {
        let scenario_id = format!("screen-{i}");
        let review_id = format!("{:064x}", i + 1);
        obligations.push(review_id.clone());
        let actual_bytes = if i == 1 || i == 4 {
            changed_png.clone()
        } else {
            base_png.clone()
        };
        capture_map.insert(scenario_id.clone(), actual_bytes.clone());

        store
            .upsert_qa_baseline(QaBaselineRecord {
                repo: "acme/app".to_owned(),
                base_sha: base_sha.clone(),
                scenario_id: scenario_id.clone(),
                viewport_key: "1280x800".to_owned(),
                dep_manifest_hash: dep_hash.clone(),
                recipe_revision: "v1".to_owned(),
                screenshot_sha256: sha256_hex(&base_png),
                artifacts_dir: format!("/baselines/{scenario_id}"),
                measurements_json: "{}".to_owned(),
                created_at: 1_700_000_000,
            })
            .await
            .unwrap();

        let prefix = format!("acme/app/pr-42/{head_sha}/{review_id}/round-1");
        dir_files.push((
            format!("{prefix}/reference.png"),
            git_blob_sha1(&base_png),
            base_png.len(),
        ));
        dir_files.push((
            format!("{prefix}/actual.png"),
            git_blob_sha1(&actual_bytes),
            actual_bytes.len(),
        ));

        let mut spec = sample_screen_spec(
            &scenario_id,
            review_id,
            format!("{:064x}", i + 101),
            base_png.clone(),
        );
        spec.reference_is_passing_baseline = true;
        spec.cached_baseline_png = Some(base_png.clone());
        spec.acceptance_details = vec!["Header matches".to_owned()];
        screens.push(spec);
    }

    MockQaGitHub::mount_pipeline(
        &mock_server,
        MockQaGitHubSpec {
            evidence_repo: "acme/app-evidence",
            product_repo: "acme/app",
            pr: 42,
            head_sha: &head_sha,
            commit_ev: &commit_ev,
            app_ids: ids,
            review_id_gh: 5001,
            gate_check_id: 8001,
        },
        MockQaBaseline {
            base_sha: &base_sha,
            policy_digest: &policy_digest,
            obligations: &obligations,
            files: &dir_files,
        },
    )
    .await;

    let capture = Arc::new(MockCapture::new(capture_map));
    let vision = Arc::new(MockVision::new(
        vec![],
        Arc::clone(&capture.active_captures),
    ));
    let pipeline = QaPipeline::new(
        store.clone(),
        github,
        Arc::clone(&capture) as Arc<dyn CaptureExecutor>,
        Arc::clone(&vision) as Arc<dyn VisionAssessor>,
    );

    let summary = pipeline
        .run(
            &PipelineConfig {
                repo: "acme/app".to_owned(),
                pr: 42,
                head_sha: head_sha.clone(),
                base_sha,
                dep_manifest_hash: dep_hash,
                recipe_revision: "v1".to_owned(),
                policy_digest,
                evidence_repo: "acme/app-evidence".to_owned(),
                app_identities: ids,
                qa_app_slug: None,
                capture_concurrency: 2,
                vision_concurrency: 6,
                upload_concurrency: 8,
                now_unix: 1_700_000_500,
                baselines_dir: None,
            },
            &SecretString::from("qa-token"),
            &SecretString::from("ev-token"),
            &screens,
        )
        .await
        .unwrap();

    assert_eq!(summary.total_screens, 6);
    assert_eq!(summary.baseline_hits, 6);
    assert_eq!(summary.base_replays, 0);
    assert_eq!(capture.base_calls.load(Ordering::SeqCst), 0);
    assert_eq!(capture.total_calls.load(Ordering::SeqCst), 6);
    assert_eq!(summary.vision_calls, 2);
    assert_eq!(summary.vision_skipped, 4);
    assert_eq!(vision.calls.load(Ordering::SeqCst), 2);
    assert_eq!(summary.verdict, QaVerdict::Passed);
    assert_eq!(summary.gate_conclusion, GateConclusion::Success);
    assert_eq!(summary.review_id_gh, 5001);
    assert_eq!(summary.gate_check_run_id, 8001);
    assert_eq!(
        store
            .list_qa_runs_for_pr_head("acme/app", 42, &head_sha)
            .await
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        store
            .list_qa_obligations("acme/app", 42, &head_sha)
            .await
            .unwrap()
            .len(),
        6
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn pipeline_capture_permit_released_before_vision_per_screen_obligations_and_cold_base_failure()
 {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("decoupled.sqlite")).unwrap();
    let mock_server = MockServer::start().await;
    let github = Arc::new(test_github_client(&mock_server));

    let (head_sha, base_sha, dep_hash, policy_digest) = (
        "1".repeat(40),
        "2".repeat(40),
        "d".repeat(64),
        "p".repeat(64),
    );
    let commit_ev = "5".repeat(40);
    let ids = AppIdentities {
        qa_app_id: 11,
        reviewer_app_id: 22,
        foreman_app_id: 33,
    };
    let base_png = make_png(32, 32, [220, 225, 230, 255], None);
    let diff_png = make_png(
        32,
        32,
        [220, 225, 230, 255],
        Some((
            PixelBox {
                x: 8,
                y: 8,
                width: 16,
                height: 16,
            },
            [10, 10, 200, 255],
        )),
    );
    let marked_img = foreman_qa::mark_findings(
        &foreman_qa::decode_png_rgba(&diff_png).unwrap(),
        &[PixelBox {
            x: 8,
            y: 8,
            width: 16,
            height: 16,
        }],
    )
    .unwrap();
    let marked_png = encode_png_rgba(&marked_img).unwrap();

    let (rev_pass, rev_fail) = ("6".repeat(64), "7".repeat(64));
    for (sc, sha) in [
        ("ok-screen", sha256_hex(&base_png)),
        ("bad-screen", sha256_hex(&base_png)),
    ] {
        store
            .upsert_qa_baseline(QaBaselineRecord {
                repo: "acme/app".to_owned(),
                base_sha: base_sha.clone(),
                scenario_id: sc.to_owned(),
                viewport_key: "1280x800".to_owned(),
                dep_manifest_hash: dep_hash.clone(),
                recipe_revision: "v1".to_owned(),
                screenshot_sha256: sha,
                artifacts_dir: "/b".to_owned(),
                measurements_json: "{}".to_owned(),
                created_at: 1_700_000_000,
            })
            .await
            .unwrap();
    }

    let p_ok = format!("acme/app/pr-12/{head_sha}/{rev_pass}/round-1");
    let p_bad = format!("acme/app/pr-12/{head_sha}/{rev_fail}/round-1");
    MockQaGitHub::mount_pipeline(
        &mock_server,
        MockQaGitHubSpec {
            evidence_repo: "acme/app-evidence",
            product_repo: "acme/app",
            pr: 12,
            head_sha: &head_sha,
            commit_ev: &commit_ev,
            app_ids: ids,
            review_id_gh: 6001,
            gate_check_id: 6002,
        },
        MockQaBaseline {
            base_sha: &base_sha,
            policy_digest: &policy_digest,
            obligations: &[rev_pass.clone(), rev_fail.clone()],
            files: &[
                (
                    format!("{p_ok}/reference.png"),
                    git_blob_sha1(&base_png),
                    base_png.len(),
                ),
                (
                    format!("{p_ok}/actual.png"),
                    git_blob_sha1(&base_png),
                    base_png.len(),
                ),
                (
                    format!("{p_bad}/reference.png"),
                    git_blob_sha1(&base_png),
                    base_png.len(),
                ),
                (
                    format!("{p_bad}/actual.png"),
                    git_blob_sha1(&diff_png),
                    diff_png.len(),
                ),
                (
                    format!("{p_bad}/marked-actual.png"),
                    git_blob_sha1(&marked_png),
                    marked_png.len(),
                ),
            ],
        },
    )
    .await;

    let mut screenshots = BTreeMap::new();
    screenshots.insert("ok-screen".to_owned(), base_png.clone());
    screenshots.insert("bad-screen".to_owned(), diff_png.clone());

    let capture = Arc::new(MockCapture::new(screenshots));
    let vision = Arc::new(MockVision::new(
        vec!["bad-screen".to_owned()],
        Arc::clone(&capture.active_captures),
    ));
    let pipeline = QaPipeline::new(
        store.clone(),
        Arc::clone(&github),
        Arc::clone(&capture) as Arc<dyn CaptureExecutor>,
        Arc::clone(&vision) as Arc<dyn VisionAssessor>,
    );

    let cfg = PipelineConfig {
        repo: "acme/app".to_owned(),
        pr: 12,
        head_sha: head_sha.clone(),
        base_sha: base_sha.clone(),
        dep_manifest_hash: dep_hash.clone(),
        recipe_revision: "v1".to_owned(),
        policy_digest,
        evidence_repo: "acme/app-evidence".to_owned(),
        app_identities: ids,
        qa_app_slug: None,
        capture_concurrency: 1,
        vision_concurrency: 4,
        upload_concurrency: 4,
        now_unix: 1_700_000_900,
        baselines_dir: None,
    };

    let mk_passing = |id: &str, rev: String, stable: String, detail: &str| {
        let mut s = sample_screen_spec(id, rev, stable, base_png.clone());
        s.reference_is_passing_baseline = true;
        s.acceptance_details = vec![detail.to_owned()];
        s
    };
    let summary = pipeline
        .run(
            &cfg,
            &SecretString::from("qa"),
            &SecretString::from("ev"),
            &[
                mk_passing("ok-screen", rev_pass.clone(), "8".repeat(64), "OK"),
                mk_passing("bad-screen", rev_fail.clone(), "9".repeat(64), "Header"),
            ],
        )
        .await
        .unwrap();

    assert!(!vision.capture_in_flight_seen.load(Ordering::SeqCst));
    assert_eq!(summary.vision_calls, 1);
    assert_eq!(summary.vision_skipped, 1);
    assert_eq!(summary.verdict, QaVerdict::Failed);
    assert_eq!(summary.gate_conclusion, GateConclusion::Failure);

    assert_eq!(
        store
            .get_qa_obligation("acme/app", 12, &head_sha, &rev_pass)
            .await
            .unwrap()
            .unwrap()
            .status,
        QaObligationStatus::Approved
    );
    assert_eq!(
        store
            .get_qa_obligation("acme/app", 12, &head_sha, &rev_fail)
            .await
            .unwrap()
            .unwrap()
            .status,
        QaObligationStatus::ChangesRequested
    );

    let mut cold_map = BTreeMap::new();
    cold_map.insert("cold-screen".to_owned(), base_png.clone());
    let mut cold_capture = MockCapture::new(cold_map);
    cold_capture.fail_base = true;
    let cold_pipeline = QaPipeline::new(store.clone(), github, Arc::new(cold_capture), vision);
    let err = cold_pipeline
        .run(
            &cfg,
            &SecretString::from("qa"),
            &SecretString::from("ev"),
            &[sample_screen_spec(
                "cold-screen",
                "a".repeat(64),
                "b".repeat(64),
                base_png,
            )],
        )
        .await
        .unwrap_err();
    assert!(matches!(err, QaError::Capture(_)));
    assert!(
        store
            .get_qa_baseline(QaBaselineQuery {
                repo: "acme/app",
                base_sha: &base_sha,
                scenario_id: "cold-screen",
                viewport_key: "1280x800",
                dep_manifest_hash: &dep_hash,
                recipe_revision: "v1",
            })
            .await
            .unwrap()
            .is_none()
    );

    store.shutdown().await.unwrap();
}
