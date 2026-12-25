mod assessor;
pub(crate) mod baseline_files;
mod default_branch;
mod recorder;
mod screen;

pub use assessor::{
    AssessmentCompleteness, RawVisionFinding, VisionAssessmentOutput, VisionAssessmentRequest,
    VisionAssessor,
};
pub use default_branch::{DefaultAssessment, DefaultFailure, DefaultOutcome, SanitizedDetail};
pub use recorder::{AssessmentConclusion, AssessmentRecorder};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foreman_github::{GitHubClient, SecretString};
use foreman_store::{QaClassification, QaObligationRecord, QaObligationStatus, QaRunStage, Store};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::error::{QaError, QaResult};
use crate::gate::{
    AppIdentities, EvidenceVerification, GateConclusion, GateEvaluation, GateEvaluationInput,
    evaluate_qa_gate, publish_qa_gate_check,
};
use crate::github_evidence::{
    GateChecksRequest, QaReviewAuthorPin, fetch_gate_checks_with, list_pr_reviews_paginated,
    validate_pr_head, validate_sha_field,
};
use crate::pr_check::CaptureExecutor;
use crate::publish::{
    DEFAULT_UPLOAD_CONCURRENCY, EvidenceUploadOutcome, PublishEvidenceRequest,
    PublishReviewRequest, PublishedReview, is_hex_64, is_safe_run_name, plan_owned_evidence_images,
    publish_evidence_images_with, publish_pr_review, validate_evidence_repo,
};
use crate::vision::{QaVerdict, fold_verdicts};
use baseline_files::BaselineFile;
use recorder::ScreenRecorder;
use screen::{ScreenArtifacts, ScreenRun};

/// Per-screen declaration passed into [`QaPipeline::run`].
#[derive(Clone)]
pub struct ScreenSpec {
    pub scenario_id: String,
    pub review_id: String,
    pub stable_id: String,
    pub run_name: String,
    pub viewport_key: String,
    pub capture_command: Vec<String>,
    pub timeout_secs: u64,
    /// Approved design reference (or passing baseline) PNG bytes.
    pub reference_png: Vec<u8>,
    /// When `true`, `reference_png` represents an already-passing baseline that allows
    /// pixel/SSIM short-circuiting of Vision LLM on identical/within-tolerance captures.
    pub reference_is_passing_baseline: bool,
    /// Optional cached baseline PNG bytes on disk/memory when a `qa_baselines` row hits.
    pub cached_baseline_png: Option<Vec<u8>>,
    pub acceptance_details: Vec<String>,
    pub accepted_differences: Vec<String>,
    pub private_contents: BTreeMap<String, SecretString>,
    /// Optional repo-relative diagnostic recipe path threaded to `diag.replay`.
    pub recipe_path: Option<String>,
    pub check_id: Option<String>,
    pub state: Option<foreman_protocol::diag::VisualState>,
    /// Optional replay steps threaded to `diag.replay`.
    pub steps: Option<Vec<serde_json::Value>>,
    /// Optional viewport width override threaded to `diag.replay`.
    pub viewport_width: Option<u32>,
    /// Optional viewport height override threaded to `diag.replay`.
    pub viewport_height: Option<u32>,
    /// Optional device scale factor override threaded to `diag.replay`.
    pub device_scale_factor: Option<f64>,
    /// Optional app origin override threaded to `diag.replay`.
    pub app_origin: Option<String>,
}

pub struct PinnedScreen {
    pub spec: ScreenSpec,
    pub recipe_revision: Option<String>,
}

/// Pipeline configuration controlling concurrency bounds and GitHub identities.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub dep_manifest_hash: String,
    pub recipe_revision: String,
    pub policy_digest: String,
    pub evidence_repo: String,
    pub app_identities: AppIdentities,
    pub qa_app_slug: Option<String>,
    pub capture_concurrency: usize,
    pub vision_concurrency: usize,
    pub upload_concurrency: usize,
    pub now_unix: i64,
    /// Optional directory where captured `main` baseline PNGs are persisted and reloaded on hit.
    pub baselines_dir: Option<PathBuf>,
}

/// Per-screen outcome recorded by [`QaPipeline::run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRunSummary {
    pub run_id: String,
    pub scenario_id: String,
    pub review_id: String,
    pub verdict: QaVerdict,
    pub baseline_hit: bool,
    pub base_replayed: bool,
    pub vision_invoked: bool,
    pub blocking_findings: usize,
}

/// Consolidated summary returned by [`QaPipeline::run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineSummary {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub verdict: QaVerdict,
    pub gate_conclusion: GateConclusion,
    pub evidence_commit: String,
    pub review_id_gh: u64,
    pub gate_check_run_id: u64,
    pub total_screens: usize,
    pub baseline_hits: usize,
    pub base_replays: usize,
    pub vision_calls: usize,
    pub vision_skipped: usize,
    pub screens: Vec<ScreenRunSummary>,
}

/// Runs capture and vision with independent concurrency limits before publishing the gate.
pub struct QaPipeline {
    store: Store,
    github: Arc<GitHubClient>,
    executor: Arc<dyn CaptureExecutor>,
    assessor: Arc<dyn VisionAssessor>,
    recorder: Option<Arc<AssessmentRecorder>>,
}

impl QaPipeline {
    pub fn new(
        store: Store,
        github: Arc<GitHubClient>,
        executor: Arc<dyn CaptureExecutor>,
        assessor: Arc<dyn VisionAssessor>,
    ) -> Self {
        Self {
            store,
            github,
            executor,
            assessor,
            recorder: None,
        }
    }

    /// Records the history of the one assessment that this pipeline runs.
    pub fn with_recorder(mut self, recorder: Arc<AssessmentRecorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    pub async fn run(
        &self,
        config: &PipelineConfig,
        qa_token: &SecretString,
        evidence_token: &SecretString,
        screens: &[ScreenSpec],
    ) -> QaResult<PipelineSummary> {
        let screens = screens
            .iter()
            .cloned()
            .map(|spec| PinnedScreen {
                spec,
                recipe_revision: None,
            })
            .collect();
        self.run_pinned(config, qa_token, evidence_token, screens)
            .await
            .map(|(summary, _)| summary)
    }

    pub async fn run_pinned(
        &self,
        config: &PipelineConfig,
        qa_token: &SecretString,
        evidence_token: &SecretString,
        screens: Vec<PinnedScreen>,
    ) -> QaResult<(PipelineSummary, GateEvaluation)> {
        config.app_identities.validate()?;
        validate_evidence_repo(&config.evidence_repo, &config.repo)?;
        let context =
            self.screen_context(config, [qa_token.clone(), evidence_token.clone()].into())?;
        let baselines = config.baselines_dir.as_deref().map(|root| (&context, root));
        validate_screens(&screens, baselines)?;
        let completed = capture_screens(&context, screens, true)
            .await
            .map_err(|failure| *failure.error)?;
        self.publish(&context, qa_token, evidence_token, completed)
            .await
    }

    fn screen_context(
        &self,
        config: &PipelineConfig,
        capture_secrets: Arc<[SecretString]>,
    ) -> QaResult<ScreenRun> {
        let (repo_slug, head_sha) = validate_pr_head(&config.repo, config.pr, &config.head_sha)?;
        let base_sha = validate_sha_field("base_sha", &config.base_sha)?;
        Ok(ScreenRun {
            store: self.store.clone(),
            executor: Arc::clone(&self.executor),
            assessor: Arc::clone(&self.assessor),
            assessment: self.recorder.clone(),
            recorder: ScreenRecorder::default(),
            capture_secrets,
            capture: Arc::new(Semaphore::new(config.capture_concurrency.max(1))),
            vision: Arc::new(Semaphore::new(config.vision_concurrency.max(1))),
            repo: repo_slug.as_str().to_owned(),
            head_sha,
            base_sha,
            config: config.clone(),
        })
    }

    async fn publish(
        &self,
        context: &ScreenRun,
        qa_token: &SecretString,
        evidence_token: &SecretString,
        mut completed: Vec<ScreenArtifacts>,
    ) -> QaResult<(PipelineSummary, GateEvaluation)> {
        let ScreenRun {
            config,
            repo,
            head_sha,
            ..
        } = context;
        let publishing = self.recorder.as_ref().map(|recorder| recorder.publishing());
        let (upload, published_review) = self
            .publish_review(context, qa_token, evidence_token, &mut completed)
            .await?;
        let (gate, evaluation) = self.publish_gate(context, qa_token, &upload).await?;
        let gate_check_run_id = gate.id;
        let screens = self.record_completed(context, completed, gate).await?;
        drop(publishing);
        if let Some(recorder) = &self.recorder {
            recorder.published();
        }

        let summary = PipelineSummary {
            repo: repo.clone(),
            pr: config.pr,
            head_sha: head_sha.clone(),
            verdict: fold_verdicts(&screens.iter().map(|item| item.verdict).collect::<Vec<_>>()),
            gate_conclusion: evaluation.conclusion,
            evidence_commit: upload.commit,
            review_id_gh: published_review.review_id_gh,
            gate_check_run_id,
            total_screens: screens.len(),
            baseline_hits: screens.iter().filter(|item| item.baseline_hit).count(),
            base_replays: screens.iter().filter(|item| item.base_replayed).count(),
            vision_calls: screens.iter().filter(|item| item.vision_invoked).count(),
            vision_skipped: screens.iter().filter(|item| !item.vision_invoked).count(),
            screens,
        };
        Ok((summary, evaluation))
    }

    async fn publish_gate(
        &self,
        context: &ScreenRun,
        qa_token: &SecretString,
        upload: &EvidenceUploadOutcome,
    ) -> QaResult<(PublishedGate, GateEvaluation)> {
        let ScreenRun {
            config,
            repo,
            head_sha,
            base_sha,
            ..
        } = context;
        let checks = fetch_gate_checks_with(
            &self.github,
            qa_token,
            GateChecksRequest {
                repo,
                pr: config.pr,
                head_sha,
                identities: config.app_identities,
            },
        )
        .await?;
        let qa_reviews = list_pr_reviews_paginated(
            &self.github,
            qa_token,
            repo,
            config.pr,
            QaReviewAuthorPin {
                app_id: config.app_identities.qa_app_id,
                slug: config.qa_app_slug.as_deref(),
            },
        )
        .await?;
        let classification = checks
            .attestation
            .as_ref()
            .map_or(QaClassification::Unknown, |att| att.classification);
        let policy_digest = checks
            .attestation
            .as_ref()
            .map_or(&config.policy_digest, |att| &att.policy_digest)
            .clone();
        let evaluation = evaluate_qa_gate(&GateEvaluationInput {
            repo: repo.clone(),
            pr: config.pr,
            head_sha: head_sha.clone(),
            base_sha: base_sha.clone(),
            app_identities: config.app_identities,
            evidence_repo: config.evidence_repo.clone(),
            attestation: checks.attestation,
            pair_review_check: checks.pair_review_check,
            qa_reviews,
            evidence_verification: EvidenceVerification::Verified {
                commit: upload.commit.clone(),
                file_count: upload.files.len(),
            },
        })?;
        let id = publish_qa_gate_check(&self.github, qa_token, repo, &evaluation).await?;
        Ok((
            PublishedGate {
                id,
                classification,
                policy_digest,
                attestation_check_id: checks.attestation_check_id,
            },
            evaluation,
        ))
    }

    async fn publish_review(
        &self,
        context: &ScreenRun,
        qa_token: &SecretString,
        evidence_token: &SecretString,
        completed: &mut [ScreenArtifacts],
    ) -> QaResult<(EvidenceUploadOutcome, PublishedReview)> {
        let ScreenRun {
            config,
            repo,
            head_sha,
            ..
        } = context;
        for (index, item) in completed.iter().enumerate() {
            self.store.upsert_qa_run(item.run_record.clone()).await?;
            if let Some(recorder) = &self.recorder {
                recorder.link_run(index, &item.run_record.run_id).await;
            }
        }
        let planned = plan_owned_evidence_images(
            completed
                .iter_mut()
                .flat_map(|item| item.evidence.drain(..)),
        )?;
        let upload = publish_evidence_images_with(
            &self.github,
            evidence_token,
            PublishEvidenceRequest {
                evidence_repo: &config.evidence_repo,
                product_repo: repo,
                planned: &planned,
                upload_concurrency: if config.upload_concurrency == 0 {
                    DEFAULT_UPLOAD_CONCURRENCY
                } else {
                    config.upload_concurrency
                },
            },
        )
        .await?;
        let published_review = publish_pr_review(
            &self.github,
            qa_token,
            &PublishReviewRequest {
                repo: repo.clone(),
                pr: config.pr,
                head_sha: head_sha.clone(),
                qa_app_id: config.app_identities.qa_app_id,
                qa_app_slug: config.qa_app_slug.clone(),
                rounds: completed.iter().map(|item| item.receipt.clone()).collect(),
                findings: completed
                    .iter_mut()
                    .flat_map(|item| item.review_findings.drain(..))
                    .collect(),
                evidence_commit: Some(upload.commit.clone()),
            },
        )
        .await?;

        let evidence_files_json = serde_json::to_string(&upload.files)?;
        for item in completed {
            item.run_record.stage = QaRunStage::Gate;
            item.run_record.evidence_commit = Some(upload.commit.clone());
            item.run_record.evidence_files_json = Some(evidence_files_json.clone());
            item.run_record.review_id_gh = Some(published_review.review_id_gh);
            item.run_record.review_url = published_review.html_url.clone();
            self.store.upsert_qa_run(item.run_record.clone()).await?;
        }

        Ok((upload, published_review))
    }

    async fn record_completed(
        &self,
        context: &ScreenRun,
        completed: Vec<ScreenArtifacts>,
        gate: PublishedGate,
    ) -> QaResult<Vec<ScreenRunSummary>> {
        let mut screens = Vec::with_capacity(completed.len());
        for mut item in completed {
            item.run_record.stage = QaRunStage::Done;
            item.run_record.gate_check_run_id = Some(gate.id);
            item.run_record.ended_at = Some(context.config.now_unix);
            self.store.upsert_qa_run(item.run_record).await?;

            let status = match item.summary.verdict {
                QaVerdict::Passed => QaObligationStatus::Approved,
                QaVerdict::Failed => QaObligationStatus::ChangesRequested,
                QaVerdict::Blocked | QaVerdict::Inconclusive => QaObligationStatus::Published,
            };
            self.store
                .upsert_qa_obligation(QaObligationRecord {
                    repo: context.repo.clone(),
                    pr: context.config.pr,
                    head_sha: context.head_sha.clone(),
                    review_id: item.summary.review_id.clone(),
                    base_sha: context.base_sha.clone(),
                    classification: gate.classification,
                    policy_digest: gate.policy_digest.clone(),
                    override_json: None,
                    delegation_json: None,
                    attestation_check_id: gate.attestation_check_id,
                    status,
                    updated_at: context.config.now_unix,
                })
                .await?;
            screens.push(item.summary);
        }
        Ok(screens)
    }
}

struct PublishedGate {
    id: u64,
    classification: QaClassification,
    policy_digest: String,
    attestation_check_id: Option<u64>,
}

async fn capture_screens(
    context: &ScreenRun,
    screens: Vec<PinnedScreen>,
    compare_base: bool,
) -> Result<Vec<ScreenArtifacts>, DefaultFailure> {
    let mut tasks = JoinSet::new();
    let mut indexed = Vec::with_capacity(screens.len());
    for (
        index,
        PinnedScreen {
            spec,
            recipe_revision,
        },
    ) in screens.into_iter().enumerate()
    {
        let mut context = context.clone();
        if let Some(revision) = recipe_revision {
            context.config.recipe_revision = revision;
        }
        context.recorder = ScreenRecorder::new(context.assessment.as_ref(), index);
        let scenario = spec.scenario_id.clone();
        tasks.spawn(async move {
            let result = context.run(spec, compare_base).await;
            context.recorder.settle(&result).await;
            result
                .map(|result| (index, result))
                .map_err(|error| DefaultFailure {
                    scenario: Some(scenario),
                    error: Box::new(error),
                })
        });
    }
    while let Some(result) = tasks.join_next().await {
        let result = result
            .map_err(|err| QaError::Capture(format!("screen worker failed: {err}")).into())
            .flatten();
        match result {
            Ok(artifacts) => indexed.push(artifacts),
            Err(failure) => {
                tasks.shutdown().await;
                return Err(failure);
            }
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    Ok(indexed
        .into_iter()
        .map(|(_, artifacts)| artifacts)
        .collect())
}

fn validate_screens(
    screens: &[PinnedScreen],
    baselines: Option<(&ScreenRun, &Path)>,
) -> QaResult<()> {
    if screens.is_empty() {
        return Err(QaError::InvalidInput {
            field: "screens",
            detail: "at least one screen is required".to_owned(),
        });
    }
    let mut seen_screen_rounds = BTreeSet::new();
    for PinnedScreen { spec: screen, .. } in screens {
        if !is_hex_64(&screen.review_id) {
            return Err(QaError::InvalidInput {
                field: "screen.review_id",
                detail: format!(
                    "screen '{}' review_id must be 64 lowercase hex chars",
                    screen.scenario_id
                ),
            });
        }
        if !is_hex_64(&screen.stable_id) {
            return Err(QaError::InvalidInput {
                field: "screen.stable_id",
                detail: format!(
                    "screen '{}' stable_id must be 64 lowercase hex chars",
                    screen.scenario_id
                ),
            });
        }
        if !is_safe_run_name(&screen.run_name) {
            return Err(QaError::InvalidInput {
                field: "screen.run_name",
                detail: format!(
                    "screen '{}' has unsafe run_name '{}'",
                    screen.scenario_id, screen.run_name
                ),
            });
        }
        if screen.viewport_key.trim().is_empty() {
            return Err(QaError::InvalidInput {
                field: "screen.viewport_key",
                detail: format!(
                    "screen '{}' viewport_key must not be empty",
                    screen.scenario_id
                ),
            });
        }
        if let Some((context, root)) = baselines
            && BaselineFile::new(root, &context.baseline_key(screen)).is_none()
        {
            return Err(QaError::InvalidInput {
                field: "baselines_dir",
                detail: format!(
                    "screen '{}' has an unsafe baseline file component",
                    screen.scenario_id
                ),
            });
        }
        if !seen_screen_rounds.insert((screen.review_id.as_str(), screen.run_name.as_str())) {
            return Err(QaError::InvalidInput {
                field: "screens",
                detail: format!(
                    "duplicate (review_id, run_name) pair ({}, {})",
                    screen.review_id, screen.run_name
                ),
            });
        }
    }

    Ok(())
}
