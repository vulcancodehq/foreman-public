use super::*;
use foreman_qa::{
    BoxFuture, CaptureOutput, CaptureRequest, CaptureWorkKind, QaResult, VisionAssessmentOutput,
    VisionAssessmentRequest, decode_png_rgba,
};
use foreman_store::{QaBaselineQuery, QaRunRecord, QaRunStage, QaRunVerdict};
use serde_json::json;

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

const FINDING_REGION: PixelBox = PixelBox {
    x: 8,
    y: 8,
    width: 16,
    height: 16,
};

struct ClaimedRoute {
    name: &'static str,
    claim: serde_json::Value,
    base_png: Option<Vec<u8>>,
    expected: (&'static str, QaRunVerdict),
}

struct ClaimedRoutes(BTreeMap<String, ClaimedRoute>);

impl CaptureExecutor for ClaimedRoutes {
    fn execute_capture<'a>(
        &'a self,
        request: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>> {
        let screenshot_png = match request.work_kind {
            CaptureWorkKind::ScreenBase => self.0[&request.scenario_id].base_png.clone(),
            _ => Some(changed_screen()),
        };
        Box::pin(async move {
            Ok(CaptureOutput {
                exit_code: 0,
                timed_out: false,
                screenshot_png,
                measurements_json: None,
                stdout_summary: String::new(),
                artifacts_dir: None,
            })
        })
    }
}

impl VisionAssessor for ClaimedRoutes {
    fn assess<'a>(
        &'a self,
        request: &'a VisionAssessmentRequest,
    ) -> BoxFuture<'a, QaResult<VisionAssessmentOutput>> {
        for image in &request.payload.images {
            if let Err(error) = decode_png_rgba(&image.bytes) {
                let error = QaError::Vision(format!("{}: {error}", image.name));
                return Box::pin(async move { Err(error) });
            }
        }
        let mut finding = json!({
            "id": "f1", "detail_id": "detail-1", "kind": "content", "severity": "high",
            "expected": "Original header", "actual": "Altered header",
            "correction": "Restore header",
            "reference_region": FINDING_REGION, "actual_region": FINDING_REGION
        });
        for (field, value) in self.0[&request.scenario_id].claim.as_object().unwrap() {
            finding[field] = value.clone();
        }
        let output = json!({"answered": true, "findings": [finding]});
        Box::pin(async move { Ok(serde_json::from_value(output).unwrap()) })
    }
}

fn plain_screen() -> Vec<u8> {
    make_png(64, 64, [240, 240, 240, 255], None)
}

fn changed_screen() -> Vec<u8> {
    let patch = (FINDING_REGION, [15, 25, 220, 255]);
    make_png(64, 64, [240, 240, 240, 255], Some(patch))
}

#[tokio::test]
async fn non_blocking_routes_require_deterministic_evidence() {
    let blocking = ("blocking", QaRunVerdict::Failed);
    let unverified = ("unverified", QaRunVerdict::Inconclusive);
    let pre_existing = ("pre_existing", QaRunVerdict::Passed);
    let differs = || Some(plain_screen());
    let matches = || Some(changed_screen());
    let flat = PixelBox {
        x: 40,
        y: 40,
        width: 8,
        height: 8,
    };
    let ambiguous = make_png(64, 64, [240, 240, 240, 255], Some((flat, [0, 0, 0, 255])));
    let resized = make_png(32, 32, [240, 240, 240, 255], None);
    let corrupt = b"not a png".to_vec();
    let outside = json!({"x": 60, "y": 8, "width": 16, "height": 16});
    let empty = json!({"x": 8, "y": 8, "width": 0, "height": 16});
    let unknown = json!({"status": "unknown_or_non_image_evidence"});
    let failed = json!({"status": "failed_check", "reason": "unreadable"});
    let claimed = || json!({"pre_existing": true});
    let flat_claimed = json!({"pre_existing": true, "actual_region": flat});
    let cases = [
        (
            "superseded",
            json!({"superseded": true}),
            differs(),
            blocking,
        ),
        (
            "undeclared",
            json!({"declared": false}),
            differs(),
            blocking,
        ),
        ("tolerated", json!({"tolerated": true}), differs(), blocking),
        (
            "missed-earlier",
            json!({"missed_earlier": true}),
            differs(),
            blocking,
        ),
        (
            "unknown-evidence",
            json!({"check_status": unknown}),
            differs(),
            unverified,
        ),
        (
            "failed-check",
            json!({"check_status": failed}),
            matches(),
            unverified,
        ),
        (
            "actual-outside",
            json!({"actual_region": outside}),
            matches(),
            unverified,
        ),
        (
            "reference-empty",
            json!({"reference_region": empty}),
            matches(),
            unverified,
        ),
        ("base-differs", claimed(), differs(), blocking),
        ("base-ambiguous", flat_claimed, Some(ambiguous), blocking),
        ("base-resized", claimed(), Some(resized), blocking),
        ("base-corrupt", claimed(), Some(corrupt), blocking),
        ("base-missing", claimed(), None, blocking),
        ("cache-stale", claimed(), differs(), blocking),
        (
            "base-matches",
            json!({"pre_existing": false}),
            matches(),
            pre_existing,
        ),
    ]
    .map(|(name, claim, base_png, expected)| ClaimedRoute {
        name,
        claim,
        base_png,
        expected,
    });

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("claims.sqlite")).unwrap();
    let mock_server = MockServer::start().await;
    let screens: Vec<_> = (1..)
        .zip(&cases)
        .map(|(n, case)| {
            let id = format!("{n:064x}");
            let mut spec = sample_screen_spec(case.name, id.clone(), id, plain_screen());
            spec.reference_is_passing_baseline = case.base_png.is_none();
            spec.cached_baseline_png = (case.name == "cache-stale").then(changed_screen);
            spec
        })
        .collect();
    let expected: BTreeMap<_, _> = screens
        .iter()
        .zip(&cases)
        .map(|(screen, case)| {
            let (route, verdict) = case.expected;
            (screen.review_id.clone(), (case.name, json!(route), verdict))
        })
        .collect();
    let claims = Arc::new(ClaimedRoutes(
        cases
            .into_iter()
            .map(|case| (case.name.to_owned(), case))
            .collect(),
    ));
    let pipeline = QaPipeline::new(
        store.clone(),
        Arc::new(test_github_client(&mock_server)),
        Arc::clone(&claims) as Arc<dyn CaptureExecutor>,
        claims,
    );
    let config = PipelineConfig {
        repo: "acme/app".to_owned(),
        pr: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        dep_manifest_hash: "1".repeat(64),
        recipe_revision: "v1".to_owned(),
        policy_digest: "9".repeat(64),
        evidence_repo: "acme/app-evidence".to_owned(),
        app_identities: AppIdentities {
            qa_app_id: 101,
            reviewer_app_id: 202,
            foreman_app_id: 303,
        },
        qa_app_slug: None,
        capture_concurrency: 4,
        vision_concurrency: 4,
        upload_concurrency: 4,
        now_unix: 1_700_000_000,
        baselines_dir: None,
    };
    store
        .upsert_qa_baseline(QaBaselineRecord {
            repo: config.repo.clone(),
            base_sha: config.base_sha.clone(),
            scenario_id: "cache-stale".to_owned(),
            viewport_key: "1280x800".to_owned(),
            dep_manifest_hash: config.dep_manifest_hash.clone(),
            recipe_revision: config.recipe_revision.clone(),
            screenshot_sha256: sha256_hex(&plain_screen()),
            artifacts_dir: String::new(),
            measurements_json: "{}".to_owned(),
            created_at: config.now_unix,
        })
        .await
        .unwrap();
    let token = SecretString::from("token");
    for screen in &screens {
        pipeline
            .run(&config, &token, &token, std::slice::from_ref(screen))
            .await
            .expect_err("GitHub is not mounted");
    }

    let actual: BTreeMap<_, _> = store
        .list_qa_runs_for_pr_head("acme/app", 7, &config.head_sha)
        .await
        .unwrap()
        .into_iter()
        .map(|run| {
            let findings: serde_json::Value = serde_json::from_str(&run.findings_json).unwrap();
            let name = expected[&run.review_id].0;
            let route = findings[0]["route"].clone();
            (run.review_id, (name, route, run.verdict.unwrap()))
        })
        .collect();
    assert_eq!(actual, expected);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn approved_design_pass_is_reused_without_vision_only_under_current_routing_rules() {
    type EditPrior = fn(&mut QaRunRecord);
    fn set_result(run: &mut QaRunRecord, result: &str) {
        run.result_json = Some(result.to_owned());
    }
    fn set_version(run: &mut QaRunRecord, version: &str) {
        set_result(
            run,
            &format!(r#"{{"deterministic_routing_version": {version}}}"#),
        );
    }
    let cases: [(&str, EditPrior, bool); 11] = [
        ("recorded-by-pipeline", |_| (), true),
        ("no-result", |run| run.result_json = None, false),
        ("malformed", |run| set_result(run, "{"), false),
        ("non-object", |run| set_result(run, "[1]"), false),
        ("no-version", |run| set_result(run, "{}"), false),
        ("older-version", |run| set_version(run, "0"), false),
        ("unknown-version", |run| set_version(run, "2"), false),
        ("string-version", |run| set_version(run, r#""1""#), false),
        ("boolean-version", |run| set_version(run, "true"), false),
        ("float-version", |run| set_version(run, "1.0"), false),
        (
            "other-reference",
            |run| run.reference_screenshot_sha256 = Some("0".repeat(64)),
            false,
        ),
    ];

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("reuse.sqlite")).unwrap();
    let mock_server = MockServer::start().await;
    let capture = Arc::new(MockCapture::new(
        cases
            .iter()
            .map(|(name, ..)| ((*name).to_owned(), changed_screen()))
            .collect(),
    ));
    let vision = Arc::new(MockVision::new(
        Vec::new(),
        Arc::clone(&capture.active_captures),
    ));
    let pipeline = QaPipeline::new(
        store.clone(),
        Arc::new(test_github_client(&mock_server)),
        capture,
        Arc::clone(&vision) as Arc<dyn VisionAssessor>,
    );
    let first_head = PipelineConfig {
        repo: "acme/app".to_owned(),
        pr: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        dep_manifest_hash: "1".repeat(64),
        recipe_revision: "v1".to_owned(),
        policy_digest: "9".repeat(64),
        evidence_repo: "acme/app-evidence".to_owned(),
        app_identities: AppIdentities {
            qa_app_id: 101,
            reviewer_app_id: 202,
            foreman_app_id: 303,
        },
        qa_app_slug: None,
        capture_concurrency: 1,
        vision_concurrency: 1,
        upload_concurrency: 1,
        now_unix: 1_700_000_000,
        baselines_dir: None,
    };
    let second_head = PipelineConfig {
        head_sha: "c".repeat(40),
        now_unix: first_head.now_unix + 1,
        ..first_head.clone()
    };
    let token = SecretString::from("token");

    for (n, (name, edit_prior, reused)) in (1..).zip(cases) {
        let id = format!("{n:064x}");
        let screen = sample_screen_spec(name, id.clone(), id.clone(), plain_screen());
        let run_on = async |config: &PipelineConfig| {
            let calls_before = vision.calls.load(Ordering::SeqCst);
            pipeline
                .run(config, &token, &token, std::slice::from_ref(&screen))
                .await
                .expect_err("GitHub is not mounted");
            let run = store
                .list_qa_runs_for_pr_head(&config.repo, config.pr, &config.head_sha)
                .await
                .unwrap()
                .into_iter()
                .find(|run| run.review_id == id)
                .unwrap();
            (run, vision.calls.load(Ordering::SeqCst) - calls_before)
        };

        let (mut prior, first_calls) = run_on(&first_head).await;
        assert_eq!(first_calls, 1, "{name}");
        prior.stage = QaRunStage::Done;
        edit_prior(&mut prior);
        store.upsert_qa_run(prior.clone()).await.unwrap();

        let (run, second_calls) = run_on(&second_head).await;
        assert_eq!(second_calls, usize::from(!reused), "{name}");
        assert_eq!(run.verdict, Some(QaRunVerdict::Passed), "{name}");
        assert_eq!(
            run.reused_from_run,
            reused.then_some(prior.run_id),
            "{name}"
        );
        let result: serde_json::Value =
            serde_json::from_str(run.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["vision_invoked"], !reused, "{name}");
        assert_eq!(result.get("diagnostics").is_some(), !reused, "{name}");
    }
    store.shutdown().await.unwrap();
}
