mod assessment;
mod capture;

use std::sync::Arc;

use foreman_github::SecretString;
use foreman_store::{PassReuseQuery, QaRunRecord, QaRunStage, Store};
use tokio::sync::Semaphore;

use super::recorder::ScreenRecorder;
use super::{AssessmentRecorder, PipelineConfig, ScreenRunSummary, ScreenSpec, VisionAssessor};
use crate::diff::sha256_hex;
use crate::error::QaResult;
use crate::github_evidence::{blocking_findings_to_review_entries, map_verdict_to_store};
use crate::pr_check::{CaptureExecutor, CaptureWorkKind};
use crate::publish::{EvidenceImageInput, ReviewFindingEntry, ReviewRoundReceipt};
use crate::vision::{DETERMINISTIC_ROUTING_VERSION, has_current_routing_version};
use assessment::Assessment;
use capture::BaselineCapture;

#[derive(Clone)]
pub(super) struct ScreenRun {
    pub(super) store: Store,
    pub(super) executor: Arc<dyn CaptureExecutor>,
    pub(super) assessor: Arc<dyn VisionAssessor>,
    pub(super) assessment: Option<Arc<AssessmentRecorder>>,
    pub(super) recorder: ScreenRecorder,
    pub(super) capture_secrets: Arc<[SecretString]>,
    pub(super) capture: Arc<Semaphore>,
    pub(super) vision: Arc<Semaphore>,
    pub(super) repo: String,
    pub(super) head_sha: String,
    pub(super) base_sha: String,
    pub(super) config: PipelineConfig,
}

pub(super) struct ScreenArtifacts {
    pub(super) summary: ScreenRunSummary,
    pub(super) run_record: QaRunRecord,
    pub(super) receipt: ReviewRoundReceipt,
    pub(super) review_findings: Vec<ReviewFindingEntry>,
    pub(super) evidence: Vec<EvidenceImageInput>,
}

impl ScreenRun {
    pub(super) async fn run(
        &self,
        mut screen: ScreenSpec,
        compare_base: bool,
    ) -> QaResult<ScreenArtifacts> {
        let (actual, _) = self
            .capture_png(&screen, CaptureWorkKind::ScreenHead)
            .await?;
        let baseline = if compare_base {
            self.capture_baseline(&mut screen).await?
        } else {
            BaselineCapture {
                hit: false,
                replayed: false,
                png: None,
            }
        };
        let actual_sha = sha256_hex(&actual);
        let reference_sha = sha256_hex(&screen.reference_png);
        let reused_from_run = self
            .reusable_pass(&screen, &actual_sha, &reference_sha)
            .await;
        let reference = std::mem::take(&mut screen.reference_png);
        let ((reference, actual), assessment) = self
            .assess(
                &screen,
                (reference, actual),
                baseline.png,
                reused_from_run.as_deref(),
            )
            .await?;

        self.record(
            screen,
            AssessedScreen {
                reference,
                actual,
                actual_sha,
                reference_sha,
                reused_from_run,
                baseline_hit: baseline.hit,
                base_replayed: baseline.replayed,
                assessment,
            },
        )
    }

    async fn reusable_pass(
        &self,
        screen: &ScreenSpec,
        actual_sha: &str,
        reference_sha: &str,
    ) -> Option<String> {
        self.store
            .find_latest_passing_qa_run(PassReuseQuery {
                repo: self.repo.clone(),
                stable_id: screen.stable_id.clone(),
                base_sha: self.base_sha.clone(),
                viewport_key: screen.viewport_key.clone(),
                dep_manifest_hash: self.config.dep_manifest_hash.clone(),
                recipe_revision: self.config.recipe_revision.clone(),
                actual_screenshot_sha256: actual_sha.to_owned(),
                reference_screenshot_sha256: Some(reference_sha.to_owned()),
            })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    repo = %self.repo, scenario_id = %screen.scenario_id,
                    review_id = %screen.review_id, %error,
                    "Visual QA pass reuse lookup failed; running a fresh assessment"
                );
                None
            })
            .filter(|run| has_current_routing_version(run.result_json.as_deref()))
            .map(|run| run.run_id)
    }

    fn record(&self, screen: ScreenSpec, measured: AssessedScreen) -> QaResult<ScreenArtifacts> {
        let AssessedScreen {
            reference,
            actual,
            actual_sha,
            reference_sha,
            reused_from_run,
            baseline_hit,
            base_replayed,
            assessment,
        } = measured;
        let review_findings = blocking_findings_to_review_entries(&assessment.findings);
        let vision_invoked = assessment.diagnostics.is_some();
        let mut result = serde_json::json!({
            "scenario_id": screen.scenario_id,
            "review_id": screen.review_id,
            "verdict": assessment.verdict.as_str(),
            "baseline_hit": baseline_hit,
            "vision_invoked": vision_invoked,
            "deterministic_routing_version": DETERMINISTIC_ROUTING_VERSION,
        });
        if let Some(diagnostics) = assessment.diagnostics {
            result["diagnostics"] = serde_json::to_value(diagnostics)?;
        }
        let result_json = serde_json::to_string(&result)?;
        let run_id = self.run_id(&screen);
        let receipt_sha256 = sha256_hex(result_json.as_bytes());
        let run_record = QaRunRecord {
            run_id: run_id.clone(),
            repo: self.repo.clone(),
            pr: self.config.pr,
            head_sha: self.head_sha.clone(),
            base_sha: self.base_sha.clone(),
            review_id: screen.review_id.clone(),
            stable_id: screen.stable_id,
            run_name: screen.run_name.clone(),
            viewport_key: screen.viewport_key,
            dep_manifest_hash: self.config.dep_manifest_hash.clone(),
            recipe_revision: self.config.recipe_revision.clone(),
            actual_screenshot_sha256: actual_sha,
            reference_screenshot_sha256: Some(reference_sha),
            stage: QaRunStage::Publish,
            verdict: Some(map_verdict_to_store(assessment.verdict)),
            reused_from_run,
            baseline_hit,
            evidence_commit: None,
            evidence_files_json: None,
            review_id_gh: None,
            review_url: None,
            gate_check_run_id: None,
            findings_json: serde_json::to_string(&assessment.findings)?,
            result_json: Some(result_json),
            started_at: self.config.now_unix,
            ended_at: None,
        };
        let prefix = format!(
            "{}/pr-{}/{}/{}/{}",
            self.repo, self.config.pr, self.head_sha, screen.review_id, screen.run_name
        );
        let evidence = evidence_images(&prefix, reference, actual, assessment.marked);

        Ok(ScreenArtifacts {
            summary: ScreenRunSummary {
                run_id,
                scenario_id: screen.scenario_id,
                review_id: screen.review_id.clone(),
                verdict: assessment.verdict,
                baseline_hit,
                base_replayed,
                vision_invoked,
                blocking_findings: review_findings.len(),
            },
            run_record,
            receipt: ReviewRoundReceipt {
                receipt_sha256,
                review_id: screen.review_id,
                run: screen.run_name,
                verdict: assessment.verdict,
            },
            review_findings,
            evidence,
        })
    }

    fn run_id(&self, screen: &ScreenSpec) -> String {
        let input = format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            self.repo,
            self.config.pr,
            self.head_sha,
            screen.review_id,
            screen.viewport_key,
            screen.run_name
        );
        format!("qa-{}", &sha256_hex(input.as_bytes())[..32])
    }
}

struct AssessedScreen {
    reference: Vec<u8>,
    actual: Vec<u8>,
    actual_sha: String,
    reference_sha: String,
    reused_from_run: Option<String>,
    baseline_hit: bool,
    base_replayed: bool,
    assessment: Assessment,
}

fn evidence_images(
    prefix: &str,
    reference: Vec<u8>,
    actual: Vec<u8>,
    marked: Option<Vec<u8>>,
) -> Vec<EvidenceImageInput> {
    [
        Some(("reference", reference)),
        Some(("actual", actual)),
        marked.map(|image| ("marked-actual", image)),
    ]
    .into_iter()
    .flatten()
    .map(|(name, bytes)| EvidenceImageInput {
        repo_path: format!("{prefix}/{name}.png"),
        bytes,
        primary: true,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{VisionAssessmentOutput, VisionAssessmentRequest};
    use crate::pr_check::BoxFuture;
    use crate::test_support::{MockCapture, make_qa_png, sample_screen_spec};
    use crate::{AppIdentities, QaVerdict};
    use serde_json::{Value, json};

    struct IncompleteVision;

    impl VisionAssessor for IncompleteVision {
        fn assess<'a>(
            &'a self,
            _request: &'a VisionAssessmentRequest,
        ) -> BoxFuture<'a, QaResult<VisionAssessmentOutput>> {
            Box::pin(async {
                Ok(VisionAssessmentOutput {
                    answered: true,
                    blocked: false.into(),
                    incomplete: true.into(),
                    limitations: true,
                    unresolved_prior: false.into(),
                    decision_requested: false,
                    findings: Vec::new(),
                })
            })
        }
    }

    fn incomplete_vision_run(store: Store, png: Vec<u8>) -> ScreenRun {
        let config = PipelineConfig {
            repo: "acme/app".into(),
            pr: 1,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            dep_manifest_hash: "c".repeat(64),
            recipe_revision: "v1".into(),
            policy_digest: "d".repeat(64),
            evidence_repo: "acme/app-evidence".into(),
            app_identities: AppIdentities {
                qa_app_id: 1,
                reviewer_app_id: 2,
                foreman_app_id: 3,
            },
            qa_app_slug: None,
            capture_concurrency: 1,
            vision_concurrency: 1,
            upload_concurrency: 1,
            now_unix: 1,
            baselines_dir: None,
        };
        ScreenRun {
            store,
            executor: Arc::new(MockCapture::new([("header".into(), png)].into())),
            assessor: Arc::new(IncompleteVision),
            assessment: None,
            recorder: ScreenRecorder::default(),
            capture_secrets: Arc::new([]),
            capture: Arc::new(Semaphore::new(config.capture_concurrency)),
            vision: Arc::new(Semaphore::new(config.vision_concurrency)),
            repo: config.repo.clone(),
            head_sha: config.head_sha.clone(),
            base_sha: config.base_sha.clone(),
            config,
        }
    }

    #[tokio::test]
    async fn screen_run_persists_diagnostics_only_when_vision_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("qa.sqlite")).unwrap();
        let png = make_qa_png(32, 32, [240, 240, 240, 255], None);
        let run = incomplete_vision_run(store.clone(), png.clone());
        let diagnostics = json!({
            "answered": true, "blocked": false, "incomplete": true, "limitations": true,
            "unresolved_prior": false, "decision_requested": false,
            "blocking_discrepancies": 0, "unverified": 0
        });
        for (review_id, passing_baseline, verdict, expected_diagnostics) in [
            (
                "1".repeat(64),
                false,
                QaVerdict::Inconclusive,
                Some(&diagnostics),
            ),
            ("2".repeat(64), true, QaVerdict::Passed, None),
        ] {
            let mut screen =
                sample_screen_spec("header", review_id.clone(), review_id, png.clone());
            screen.reference_is_passing_baseline = passing_baseline;
            let artifacts = run.run(screen, false).await.unwrap();
            assert_eq!(artifacts.summary.verdict, verdict);
            store.upsert_qa_run(artifacts.run_record).await.unwrap();
            let runs = store
                .list_qa_runs_for_pr_head(&run.repo, run.config.pr, &run.head_sha)
                .await
                .unwrap();
            let row = runs
                .iter()
                .find(|row| row.run_id == artifacts.summary.run_id)
                .unwrap();
            assert_eq!(row.findings_json, "[]");
            let result: Value = serde_json::from_str(row.result_json.as_deref().unwrap()).unwrap();
            assert_eq!(result["scenario_id"], "header");
            assert_eq!(result["review_id"], artifacts.summary.review_id);
            assert_eq!(result["verdict"], verdict.as_str());
            assert_eq!(result["baseline_hit"], false);
            assert_eq!(result["vision_invoked"], !passing_baseline);
            assert_eq!(result["deterministic_routing_version"], 1);
            assert_eq!(result.get("diagnostics"), expected_diagnostics);
        }
    }

    #[tokio::test]
    async fn failed_pass_reuse_lookup_runs_a_fresh_assessment() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("qa.sqlite")).unwrap();
        let png = make_qa_png(32, 32, [240, 240, 240, 255], None);
        let run = incomplete_vision_run(store.clone(), png.clone());
        store.shutdown().await.unwrap();
        let id = "3".repeat(64);
        let screen = sample_screen_spec("header", id.clone(), id, png);
        let artifacts = run.run(screen, false).await.unwrap();
        assert!(artifacts.summary.vision_invoked);
        assert_eq!(artifacts.run_record.reused_from_run, None);
    }
}
