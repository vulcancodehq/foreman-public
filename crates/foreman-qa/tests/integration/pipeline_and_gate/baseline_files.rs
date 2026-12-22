use super::*;

const REPO: &str = "acme/.sample__app";
const APP_IDENTITIES: AppIdentities = AppIdentities {
    qa_app_id: 3001,
    reviewer_app_id: 2001,
    foreman_app_id: 1001,
};

fn baseline_config(
    baselines_dir: std::path::PathBuf,
    base_sha: &str,
    head_sha: &str,
    now_unix: i64,
) -> PipelineConfig {
    PipelineConfig {
        repo: REPO.to_owned(),
        pr: 15,
        head_sha: head_sha.to_owned(),
        base_sha: base_sha.to_owned(),
        dep_manifest_hash: "dep-1".to_owned(),
        recipe_revision: base_sha.to_owned(),
        policy_digest: "e".repeat(64),
        evidence_repo: "acme/ev".to_owned(),
        app_identities: APP_IDENTITIES,
        qa_app_slug: None,
        capture_concurrency: 2,
        vision_concurrency: 2,
        upload_concurrency: 2,
        now_unix,
        baselines_dir: Some(baselines_dir),
    }
}

#[tokio::test]
async fn baseline_disk_persistence_reload_and_missing_corrupt_symlink_fallback_to_recapture() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qa.db")).unwrap();
    let baselines_dir = dir.path().join("baselines");

    let base_sha = "b".repeat(40);
    let head1 = "1".repeat(40);
    let head2 = "2".repeat(40);
    let head3 = "3".repeat(40);
    let head4 = "4".repeat(40);
    let head5 = "5".repeat(40);
    let rev_id = "9".repeat(64);

    let base_png = make_png(16, 16, [40, 80, 120, 255], None);
    let mock_server = MockServer::start().await;
    let current_head = MockQaGitHub::mount_dynamic(
        &mock_server,
        MockQaGitHubSpec {
            evidence_repo: "acme/ev",
            product_repo: REPO,
            pr: 15,
            head_sha: &head1,
            commit_ev: &"c".repeat(40),
            app_ids: APP_IDENTITIES,
            review_id_gh: 101,
            gate_check_id: 8801,
        },
        None,
    )
    .await;

    let github = Arc::new(test_github_client(&mock_server));
    let capture = Arc::new(MockCapture::new(BTreeMap::from([(
        "hero".to_owned(),
        base_png.clone(),
    )])));
    let vision = Arc::new(MockVision::new(
        Vec::new(),
        Arc::clone(&capture.active_captures),
    ));
    let pipe = QaPipeline::new(
        store,
        github,
        Arc::clone(&capture) as Arc<dyn CaptureExecutor>,
        vision,
    );

    let mk_screen = || {
        let mut s = sample_screen_spec("hero", rev_id.clone(), rev_id.clone(), base_png.clone());
        s.viewport_key = "1440x900@1".to_owned();
        s.viewport_width = Some(1440);
        s.viewport_height = Some(900);
        s.device_scale_factor = Some(1.0);
        s.capture_command = vec!["echo".to_owned(), "ok".to_owned()];
        s.acceptance_details = vec!["Hero visible".to_owned()];
        s
    };

    let run_head = |head: &str, now_unix: i64| {
        *current_head.lock().unwrap() = head.to_owned();
        let cfg = baseline_config(baselines_dir.clone(), &base_sha, head, now_unix);
        let pipe = &pipe;
        let sc = mk_screen();
        async move {
            pipe.run(
                &cfg,
                &SecretString::from("qa"),
                &SecretString::from("ev"),
                &[sc],
            )
            .await
            .unwrap()
        }
    };

    let png_path = baselines_dir
        .join("acme")
        .join(".sample__app")
        .join(&base_sha)
        .join("hero")
        .join("1440x900@1.png");

    let r1 = run_head(&head1, 1_700_000_100).await;
    assert_eq!((r1.baseline_hits, r1.base_replays), (0, 1));
    assert_eq!(capture.base_calls.load(Ordering::SeqCst), 1);
    assert!(png_path.is_file());

    let r2 = run_head(&head2, 1_700_000_200).await;
    assert_eq!((r2.baseline_hits, r2.base_replays), (1, 0));
    assert_eq!(capture.base_calls.load(Ordering::SeqCst), 1);

    std::fs::write(&png_path, b"corrupted-bytes").unwrap();
    let r3 = run_head(&head3, 1_700_000_300).await;
    assert_eq!((r3.baseline_hits, r3.base_replays), (0, 1));
    assert_eq!(capture.base_calls.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read(&png_path).unwrap(), base_png);

    std::fs::remove_file(&png_path).unwrap();
    let r4 = run_head(&head4, 1_700_000_400).await;
    assert_eq!((r4.baseline_hits, r4.base_replays), (0, 1));
    assert_eq!(capture.base_calls.load(Ordering::SeqCst), 3);
    assert_eq!(std::fs::read(&png_path).unwrap(), base_png);

    #[cfg(unix)]
    {
        let decoy = dir.path().join("decoy.png");
        std::fs::write(&decoy, &base_png).unwrap();
        std::fs::remove_file(&png_path).unwrap();
        std::os::unix::fs::symlink(&decoy, &png_path).unwrap();
        let r5 = run_head(&head5, 1_700_000_500).await;
        assert_eq!((r5.baseline_hits, r5.base_replays), (0, 1));
        assert_eq!(capture.base_calls.load(Ordering::SeqCst), 4);
        assert!(
            std::fs::symlink_metadata(&png_path)
                .unwrap()
                .file_type()
                .is_file()
        );
    }
}

#[tokio::test]
async fn invalid_baseline_key_refuses_before_capturing_any_screen() {
    let dir = tempdir().unwrap();
    let cfg = baseline_config(
        dir.path().join("baselines"),
        &"b".repeat(40),
        &"1".repeat(40),
        0,
    );
    let png = make_png(16, 16, [40, 80, 120, 255], None);
    let mock_server = MockServer::start().await;
    let capture = Arc::new(MockCapture::new(BTreeMap::from([
        ("hero".to_owned(), png.clone()),
        ("detail".to_owned(), png.clone()),
    ])));
    let pipe = QaPipeline::new(
        Store::open(dir.path().join("qa.db")).unwrap(),
        Arc::new(test_github_client(&mock_server)),
        Arc::clone(&capture) as Arc<dyn CaptureExecutor>,
        Arc::new(MockVision::new(
            Vec::new(),
            Arc::clone(&capture.active_captures),
        )),
    );
    let valid = sample_screen_spec("hero", "9".repeat(64), "9".repeat(64), png.clone());
    let mut invalid = sample_screen_spec("detail", "8".repeat(64), "8".repeat(64), png);
    invalid.viewport_key = "invalid viewport".to_owned();

    let result = pipe
        .run(
            &cfg,
            &SecretString::from("qa"),
            &SecretString::from("ev"),
            &[valid, invalid],
        )
        .await;

    assert!(matches!(
        result,
        Err(QaError::InvalidInput {
            field: "baselines_dir",
            ..
        })
    ));
    assert_eq!(capture.total_calls.load(Ordering::SeqCst), 0);
}
