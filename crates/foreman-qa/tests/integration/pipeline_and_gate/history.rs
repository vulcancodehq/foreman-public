use foreman_ipc::transcript::{
    CapturedOutput, CapturedStream, OutputEnd, Transcript, TranscriptDir,
};
use foreman_protocol::observability::{
    AssessmentDetailResult, AssessmentStatus, AssessmentTargetKind, CaptureStatus, ScreenPhase,
    ScreenStatus,
};
use foreman_qa::pipeline::PinnedScreen;
use foreman_qa::{
    AssessmentConclusion, AssessmentRecorder, BoxFuture, CaptureOutput, CaptureRequest,
    CaptureWorkKind, QaResult, VisionAssessmentOutput, VisionAssessmentRequest,
};
use foreman_store::{NewQaAssessment, NewQaAssessmentScreen};
use uuid::Uuid;

use super::*;

const PRIVATE: &str = "synthetic private caption";
const QA_TOKEN: &str = "synthetic-qa-token";
const VIEWPORT: &str = "1280x800";

/// Behaves as the name of the scenario says. `fails` waits until `passes` has its verdict and
/// `hangs` has begun.
struct ScriptedCapture {
    store: Store,
    png: Vec<u8>,
    hanging: tokio::sync::Semaphore,
}

impl CaptureExecutor for ScriptedCapture {
    fn execute_capture<'a>(
        &'a self,
        request: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>> {
        let output = |exit_code, stdout_summary: String| CaptureOutput {
            exit_code,
            timed_out: false,
            screenshot_png: Some(self.png.clone()),
            measurements_json: None,
            stdout_summary,
            artifacts_dir: None,
        };
        Box::pin(async move {
            let base = request.work_kind == CaptureWorkKind::ScreenBase;
            match request.scenario_id.as_str() {
                "hangs" => {
                    self.hanging.add_permits(1);
                    std::future::pending().await
                }
                "fails" => {
                    let _started = self.hanging.acquire().await.unwrap();
                    while !detail(&self.store).await.screens[0].verdict.is_some() {
                        tokio::task::yield_now().await;
                    }
                    Err(QaError::Capture(format!("lost {QA_TOKEN}")))
                }
                "base-fails" if base => Ok(output(1, "base is broken".into())),
                _ => Ok(output(0, format!("shows {PRIVATE}\nused {QA_TOKEN}"))),
            }
        })
    }
}

struct ScriptedVision;

impl VisionAssessor for ScriptedVision {
    fn assess<'a>(
        &'a self,
        request: &'a VisionAssessmentRequest,
    ) -> BoxFuture<'a, QaResult<VisionAssessmentOutput>> {
        Box::pin(async move {
            let stream = |text: &'static str| CapturedStream {
                bytes: text.as_bytes(),
                truncated: false,
            };
            request.transcript.output(CapturedOutput {
                stdout: stream("saw synthetic private caption\n"),
                stderr: stream(""),
                end: OutputEnd::Exited,
            });
            Err(QaError::Vision("model refused".into()))
        })
    }
}

async fn detail(store: &Store) -> AssessmentDetailResult {
    let id = Uuid::nil().to_string();
    store.qa_assessment_detail(&id).await.unwrap().unwrap()
}

struct History {
    detail: AssessmentDetailResult,
    records: Vec<serde_json::Value>,
}

/// Runs the scenarios as the screens of one default-branch assessment.
async fn assess(scenarios: &[&str], compare_base: bool) -> History {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("qad.db")).unwrap();
    let png = make_png(16, 16, [20, 40, 60, 255], None);
    let screens: Vec<_> = (1..)
        .zip(scenarios)
        .map(|(n, scenario)| {
            let review_id = format!("{n:064x}");
            let mut spec = sample_screen_spec(scenario, review_id.clone(), review_id, png.clone());
            spec.viewport_key = VIEWPORT.into();
            spec.reference_is_passing_baseline = *scenario == "passes";
            let private = SecretString::from(PRIVATE);
            spec.private_contents = BTreeMap::from([("caption".to_owned(), private)]);
            PinnedScreen {
                spec,
                recipe_revision: None,
            }
        })
        .collect();
    let new = NewQaAssessment {
        assessment_id: Uuid::nil().to_string(),
        request_task_id: "task".into(),
        repo: "acme/app".into(),
        pr: 3,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        target_kind: AssessmentTargetKind::DefaultBranch,
        corr_issue: None,
        corr_attempt_id: None,
        harness: None,
        model: None,
        effort: None,
        started_at_ms: 5,
        screens: screens
            .iter()
            .map(|screen| NewQaAssessmentScreen {
                scenario_id: screen.spec.scenario_id.clone(),
                review_id: screen.spec.review_id.clone(),
                run_name: screen.spec.run_name.clone(),
                viewport_key: screen.spec.viewport_key.clone(),
            })
            .collect(),
    };
    let transcripts = dir.path().join("transcripts");
    let transcript_dir = TranscriptDir::new(transcripts.clone());
    let open = || Transcript::open(&transcript_dir, Uuid::nil(), 1 << 20, || 9);
    let recorder = AssessmentRecorder::begin(store.clone(), open, new, &screens)
        .await
        .unwrap();
    let before = detail(&store).await;
    assert_eq!(before.assessment.status, AssessmentStatus::Running);
    assert!(
        before
            .screens
            .iter()
            .all(|s| s.status == ScreenStatus::Pending)
    );

    let tokens = [SecretString::from(QA_TOKEN)];
    recorder.protect(&tokens);
    let gh = MockServer::start().await;
    let capture = ScriptedCapture {
        store: store.clone(),
        png,
        hanging: tokio::sync::Semaphore::new(0),
    };
    let pipeline = QaPipeline::new(
        store.clone(),
        Arc::new(test_github_client(&gh)),
        Arc::new(capture),
        Arc::new(ScriptedVision),
    )
    .with_recorder(Arc::clone(&recorder));
    let config = PipelineConfig {
        repo: "acme/app".into(),
        pr: 3,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        dep_manifest_hash: "1".repeat(64),
        recipe_revision: "v1".into(),
        policy_digest: "9".repeat(64),
        evidence_repo: "acme/app-evidence".into(),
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
    if compare_base {
        let run = pipeline.run_pinned(&config, &tokens[0], &tokens[0], screens);
        run.await.unwrap_err();
    } else {
        let run = pipeline.assess_default(&config, screens, tokens.into());
        let _ = run.await;
    }
    recorder.finish(AssessmentConclusion::Finished).await;
    let stored = std::fs::read_to_string(transcripts.join(format!("{}.jsonl", Uuid::nil())));
    let stored = stored.unwrap();
    for secret in [PRIVATE, QA_TOKEN] {
        assert!(!stored.contains(secret), "{stored}");
    }
    let history = History {
        detail: detail(&store).await,
        records: stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
    };
    store.shutdown().await.unwrap();
    history
}

#[tokio::test]
async fn a_failed_screen_hides_neither_the_verdicts_nor_the_progress_of_the_others() {
    let History { detail, records } = assess(&["passes", "hangs", "fails"], false).await;
    let [passed, cut, failed] = detail.screens.as_slice() else {
        panic!("{detail:?}")
    };
    assert_eq!(
        (
            passed.status,
            passed.verdict.as_deref(),
            passed.failing_phase
        ),
        (ScreenStatus::Completed, Some("passed"), None)
    );
    assert_eq!(
        (cut.status, cut.failing_phase, cut.verdict.as_deref()),
        (
            ScreenStatus::Cancelled,
            Some(ScreenPhase::CaptureHead),
            None
        )
    );
    assert_eq!(
        (
            failed.status,
            failed.failing_phase,
            failed.error_code.as_deref()
        ),
        (
            ScreenStatus::Failed,
            Some(ScreenPhase::CaptureHead),
            Some("capture_failed")
        )
    );
    let summary = &detail.assessment;
    assert_eq!(summary.status, AssessmentStatus::Partial);
    assert_eq!(
        (
            summary.screens_total,
            summary.screens_passed,
            summary.screens_failed
        ),
        (3, 1, 1)
    );
    assert_eq!(summary.error_code.as_deref(), Some("capture_failed"));
    assert_eq!(summary.capture_status, CaptureStatus::Partial);
    assert!(summary.duration_ms.is_some());
    let phases = summary.phases_ms.unwrap();
    assert!(phases.capture_ms.is_some() && phases.vision_ms.is_some());
    assert_eq!((phases.baseline_ms, phases.publish_ms), (None, None));

    let of = |index: u64, phase: &str| -> Vec<&serde_json::Value> {
        records
            .iter()
            .filter(|r| r["screen_index"] == index && r["phase"] == phase)
            .collect()
    };
    let captured = of(0, "capture_head");
    let texts: Vec<_> = captured.iter().filter_map(|r| r["text"].as_str()).collect();
    assert_eq!(texts, ["shows [REDACTED]", "used [REDACTED]"]);
    for record in &captured {
        assert_eq!(record["scenario_id"], "passes");
        assert_eq!(record["review_id"], passed.review_id.as_deref().unwrap());
        assert_eq!(record["run_name"], passed.run_name.as_deref().unwrap());
        assert_eq!(record["viewport"], VIEWPORT);
    }
    assert_eq!(of(2, "capture_head")[0]["error_code"], "capture_failed");
    assert_eq!(of(1, "meta")[0]["status"], "cancelled");
    assert_eq!(of(0, "meta")[0]["verdict"], "passed");
    assert!(!records.iter().any(|r| r.to_string().contains("lost")));
}

#[tokio::test]
async fn each_failure_names_its_step_and_whether_the_model_ran() {
    for (scenario, compare_base, phase, code, invoked) in [
        (
            "fails-in-vision",
            false,
            ScreenPhase::Vision,
            "vision_failed",
            true,
        ),
        (
            "fails-in-vision",
            true,
            ScreenPhase::Vision,
            "vision_failed",
            true,
        ),
        (
            "base-fails",
            true,
            ScreenPhase::CaptureBase,
            "capture_failed",
            false,
        ),
    ] {
        let History { detail, records } = assess(&[scenario], compare_base).await;
        let screen = &detail.screens[0];
        assert_eq!(screen.status, ScreenStatus::Failed);
        assert_eq!(screen.failing_phase, Some(phase), "{scenario}");
        assert_eq!(screen.error_code.as_deref(), Some(code));
        assert_eq!(screen.vision_invoked, invoked);
        assert_eq!(screen.linked_run_id, None);
        let summary = &detail.assessment;
        assert_eq!(summary.status, AssessmentStatus::Failed);
        assert_eq!(summary.vision_invoked, u64::from(invoked));
        assert_eq!(summary.capture_status, CaptureStatus::Complete);
        let phases = summary.phases_ms.unwrap();
        assert_eq!(phases.baseline_ms.is_some(), compare_base);
        let text = |phase: &str| {
            let found = records
                .iter()
                .find(|r| r["phase"] == phase && !r["text"].is_null());
            found.map(|r| r["text"].as_str().unwrap().to_owned())
        };
        let seen = invoked.then(|| "saw [REDACTED]".to_owned());
        assert_eq!(text("vision"), seen);
        let base = match scenario {
            "base-fails" => Some("base is broken".to_owned()),
            _ => compare_base.then(|| "shows [REDACTED]".to_owned()),
        };
        assert_eq!(text("capture_base"), base, "{scenario}");
        let ends: Vec<_> = records
            .iter()
            .filter(|r| r["event"] == "screen_end")
            .collect();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["error_code"], code);
        for output in ["base is broken", "model refused"] {
            assert!(!ends[0].to_string().contains(output));
        }
    }
}
