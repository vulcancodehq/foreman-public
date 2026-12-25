use foreman_qa::BaselineKey;
use foreman_qa::baseline::BaselineStore;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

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
    let head6 = "6".repeat(40);
    let head7 = "7".repeat(40);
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
    let baselines = BaselineStore::new(store.clone());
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

    let run_in = |root: &std::path::Path, head: &str, now_unix: i64| {
        *current_head.lock().unwrap() = head.to_owned();
        let cfg = baseline_config(root.to_path_buf(), &base_sha, head, now_unix);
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

    let run_head = |head: &str, now_unix: i64| run_in(&baselines_dir, head, now_unix);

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
    let key = BaselineKey {
        repo: REPO.to_owned(),
        base_sha: base_sha.clone(),
        scenario_id: "hero".to_owned(),
        viewport_key: "1440x900@1".to_owned(),
    };
    let served = baselines
        .lookup_matching_baseline(&key, "dep-1", &base_sha)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(served.created_at, 1_700_000_200);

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

        std::fs::create_dir(baselines_dir.join("child")).unwrap();
        let through_parent = baselines_dir.join("child/..");
        let r7 = run_in(&through_parent, &head7, 1_700_000_550).await;
        assert_eq!((r7.baseline_hits, r7.base_replays), (1, 0));

        let moved = dir.path().join("moved");
        std::fs::rename(&baselines_dir, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &baselines_dir).unwrap();
        let r6 = run_head(&head6, 1_700_000_600).await;
        assert_eq!((r6.baseline_hits, r6.base_replays), (0, 1));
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

async fn put_unused(baselines: &BaselineStore, base_sha: &str, scenario_id: &str) {
    baselines
        .put_baseline(QaBaselineRecord {
            repo: REPO.to_owned(),
            base_sha: base_sha.to_owned(),
            scenario_id: scenario_id.to_owned(),
            viewport_key: "desktop".to_owned(),
            dep_manifest_hash: "dep-1".to_owned(),
            recipe_revision: base_sha.to_owned(),
            screenshot_sha256: "0".repeat(64),
            artifacts_dir: String::new(),
            measurements_json: "{}".to_owned(),
            created_at: 0,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn superseded_files_are_removed_without_following_symlinks() {
    let dir = tempdir().unwrap();
    let baselines = BaselineStore::new(Store::open(dir.path().join("qa.db")).unwrap());
    let root = dir.path().join("baselines");
    let repo_dir = root.join(REPO);
    let outside = dir.path().join("outside");
    let outside_png = outside.join("hero/desktop.png");
    std::fs::create_dir_all(outside.join("hero")).unwrap();
    std::fs::write(&outside_png, b"outside").unwrap();
    let base = |ch: char| ch.to_string().repeat(40);
    let png = |ch: char, scenario: &str| repo_dir.join(base(ch)).join(scenario).join("desktop.png");
    for path in [png('a', "hero"), png('b', "hero"), png('b', "detail")] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"png").unwrap();
    }
    std::fs::create_dir_all(png('c', "hero").parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside_png, png('c', "hero")).unwrap();
    std::os::unix::fs::symlink(&outside, repo_dir.join(base('d'))).unwrap();
    std::fs::create_dir_all(repo_dir.join(base('e'))).unwrap();
    std::os::unix::fs::symlink(outside.join("hero"), repo_dir.join(base('e')).join("hero"))
        .unwrap();
    std::fs::create_dir_all(repo_dir.join(base('f'))).unwrap();

    let nested = png('2', "hero").join("keep");
    std::fs::create_dir_all(png('2', "hero")).unwrap();
    std::fs::write(&nested, b"keep").unwrap();
    let sibling = png('3', "hero").with_file_name("mobile.png");
    std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    std::fs::write(&sibling, b"sibling").unwrap();
    std::fs::write(png('3', "hero"), b"png").unwrap();
    std::fs::create_dir_all(png('4', "hero").parent().unwrap()).unwrap();
    std::fs::write(png('4', "hero"), b"png").unwrap();
    let not_utf8 = png('4', "hero").with_file_name(OsStr::from_bytes(b"\xff"));
    let accepts_non_utf8 = std::fs::write(&not_utf8, b"keep").is_ok();

    let cases = [
        ('a', "hero", true),
        ('b', "hero", true),
        ('c', "hero", true),
        ('d', "hero", false),
        ('e', "hero", false),
        ('f', "hero", true),
        ('0', "hero", true),
        ('1', "invalid scenario", true),
        ('2', "hero", false),
        ('3', "hero", true),
        ('4', "hero", true),
    ];
    for (ch, scenario, _) in cases {
        put_unused(&baselines, &base(ch), scenario).await;
    }
    let now = 1_700_000_000;
    let groups = baselines.superseded(REPO, now).await.unwrap();
    assert_eq!(groups.len(), cases.len());
    let mut removed = Vec::new();
    for group in groups {
        let (ch, _, removable) = cases
            .into_iter()
            .find(|(ch, ..)| base(*ch) == group.key().base_sha)
            .unwrap();
        for _ in 0..2 {
            let removal = BaselineStore::remove_file(&root, &group);
            assert_eq!(removal.is_ok(), removable, "{ch}: {removal:?}");
        }
        if removable {
            removed.push(group);
        }
    }
    baselines.delete_rows(removed).await.unwrap();

    let kept = baselines.superseded(REPO, now).await.unwrap();
    let kept: Vec<_> = kept
        .iter()
        .map(|group| group.key().base_sha.clone())
        .collect();
    assert_eq!(kept, [base('2'), base('d'), base('e')]);
    assert_eq!(std::fs::read(&nested).unwrap(), b"keep");
    assert_eq!(std::fs::read(&sibling).unwrap(), b"sibling");
    assert!(!png('3', "hero").exists() && !png('4', "hero").exists());
    assert_eq!(not_utf8.exists(), accepts_non_utf8);
    assert_eq!(std::fs::read(&outside_png).unwrap(), b"outside");
    let mut left: Vec<_> = std::fs::read_dir(&repo_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort_unstable();
    let mut expected = vec![base('2'), base('3'), base('b'), base('d'), base('e')];
    if accepts_non_utf8 {
        expected.insert(2, base('4'));
    }
    assert_eq!(left, expected);
    assert!(png('b', "detail").is_file());
    assert!(!png('b', "hero").parent().unwrap().exists());
}

#[tokio::test]
async fn a_symlinked_baselines_root_is_never_followed_for_removal() {
    let dir = tempdir().unwrap();
    let baselines = BaselineStore::new(Store::open(dir.path().join("qa.db")).unwrap());
    let base_sha = "a".repeat(40);
    put_unused(&baselines, &base_sha, "hero").await;
    let real = dir.path().join("real");
    let png = real.join(REPO).join(&base_sha).join("hero/desktop.png");
    std::fs::create_dir_all(png.parent().unwrap()).unwrap();
    std::fs::write(&png, b"png").unwrap();
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let dangling = dir.path().join("dangling");
    std::os::unix::fs::symlink(dir.path().join("absent"), &dangling).unwrap();

    let [group] = baselines
        .superseded(REPO, 1_700_000_000)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    for root in [&linked, &linked.join(""), &linked.join("."), &dangling] {
        let removal = BaselineStore::remove_file(root, &group);
        assert!(removal.is_err(), "{}", root.display());
        assert_eq!(std::fs::read(&png).unwrap(), b"png");
    }
    std::fs::create_dir(real.join("child")).unwrap();
    for root in [real.clone(), real.join("child/..")] {
        std::fs::create_dir_all(png.parent().unwrap()).unwrap();
        std::fs::write(&png, b"png").unwrap();
        BaselineStore::remove_file(&root, &group).unwrap();
        assert!(real.join(REPO).is_dir());
        assert!(!real.join(REPO).join(&base_sha).exists());
    }
}
