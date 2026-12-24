use std::fmt::{self, Write as _};
use std::sync::Arc;

use foreman_git::redact_url_credentials;
use foreman_github::{ExposeSecret, RequestOptions, SecretString};
use foreman_protocol::events::{VisualDefaultScenario, VisualScenarioVerdict};
use foreman_protocol::redact_secrets;
use foreman_store::QaDefaultRunRecord;
use serde::Serialize;
use serde_json::json;

use super::{PinnedScreen, PipelineConfig, QaPipeline, capture_screens, validate_screens};
use crate::error::{QaError, QaResult};
use crate::github_evidence::{map_verdict_to_store, validate_pr_head};
use crate::vision::{QaVerdict, fold_verdicts};

const MAX_DETAIL_BYTES: usize = 2 * 1024;
const MAX_CHECK_BODY_BYTES: usize = 20 * 1024;

#[derive(Debug)]
pub struct DefaultAssessment {
    pub verdict: QaVerdict,
    pub scenarios: Vec<VisualDefaultScenario>,
}

#[derive(Debug)]
pub struct DefaultFailure {
    pub scenario: Option<String>,
    pub error: Box<QaError>,
}

impl From<QaError> for DefaultFailure {
    fn from(error: QaError) -> Self {
        Self {
            scenario: None,
            error: Box::new(error),
        }
    }
}

#[derive(Debug)]
pub enum DefaultOutcome {
    Assessed(DefaultAssessment),
    Blocked {
        scenario: Option<String>,
        detail: SanitizedDetail,
    },
}

impl DefaultOutcome {
    pub const fn verdict(&self) -> QaVerdict {
        match self {
            Self::Assessed(assessment) => assessment.verdict,
            Self::Blocked { .. } => QaVerdict::Blocked,
        }
    }

    fn check_text(&self) -> String {
        let body = match self {
            Self::Assessed(assessment) if assessment.scenarios.is_empty() => {
                return "No scenario was eligible for assessment.".to_owned();
            }
            Self::Assessed(assessment) => scenario_lines(&assessment.scenarios),
            Self::Blocked { scenario, detail } => match scenario {
                Some(scenario) => format!("Scenario {scenario}\n{detail}"),
                None => detail.to_string(),
            },
        };
        fenced_text(body)
    }
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct SanitizedDetail(String);

impl SanitizedDetail {
    pub fn new(text: &str, known: &[SecretString]) -> Self {
        Self::with_limit(text, known, MAX_DETAIL_BYTES)
    }

    pub(super) fn with_limit<'a>(
        text: &str,
        known: impl IntoIterator<Item = &'a SecretString>,
        max_bytes: usize,
    ) -> Self {
        let known: Vec<_> = known.into_iter().map(ExposeSecret::expose_secret).collect();
        let mut detail = redact_secrets(&redact_url_credentials(text), &known);
        detail.truncate(detail.floor_char_boundary(max_bytes));
        Self(detail)
    }
}

impl fmt::Display for SanitizedDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl QaPipeline {
    pub async fn assess_default(
        &self,
        config: &PipelineConfig,
        screens: Vec<PinnedScreen>,
        known_secrets: Arc<[SecretString]>,
    ) -> Result<DefaultAssessment, DefaultFailure> {
        config.app_identities.validate()?;
        if screens.is_empty() {
            return Ok(DefaultAssessment {
                verdict: QaVerdict::Passed,
                scenarios: Vec::new(),
            });
        }
        let context = self.screen_context(config, known_secrets)?;
        validate_screens(&screens, None)?;
        let completed = capture_screens(&context, screens, false).await?;
        let verdicts: Vec<_> = completed.iter().map(|item| item.summary.verdict).collect();
        let scenarios = completed
            .into_iter()
            .map(|item| VisualDefaultScenario {
                scenario: item.summary.scenario_id,
                review_id: item.summary.review_id,
                run: item.receipt.run,
                verdict: match item.summary.verdict {
                    QaVerdict::Passed => VisualScenarioVerdict::Passed,
                    QaVerdict::Failed => VisualScenarioVerdict::Failed,
                    QaVerdict::Blocked => VisualScenarioVerdict::Blocked,
                    QaVerdict::Inconclusive => VisualScenarioVerdict::Inconclusive,
                },
            })
            .collect();
        Ok(DefaultAssessment {
            verdict: fold_verdicts(&verdicts),
            scenarios,
        })
    }

    pub async fn publish_default(
        &self,
        token: &SecretString,
        config: &PipelineConfig,
        outcome: &DefaultOutcome,
    ) -> QaResult<()> {
        let publishing = self.recorder.as_ref().map(|recorder| recorder.publishing());
        let (repo, head) = validate_pr_head(&config.repo, config.pr, &config.head_sha)?;
        let verdict = outcome.verdict();
        let (scenario, detail, scenarios) = match outcome {
            DefaultOutcome::Assessed(assessment) => (None, None, assessment.scenarios.as_slice()),
            DefaultOutcome::Blocked { scenario, detail } => {
                (scenario.clone(), Some(detail.to_string()), &[][..])
            }
        };
        self.store
            .upsert_qa_default_run(QaDefaultRunRecord {
                repo: repo.as_str().to_owned(),
                pr: config.pr,
                commit_sha: head.clone(),
                policy_digest: config.policy_digest.clone(),
                verdict: map_verdict_to_store(verdict),
                scenario,
                detail,
                scenarios_json: serde_json::to_string(scenarios)?,
                recorded_at: config.now_unix,
            })
            .await?;

        let name = "Visual QA (default branch)";
        let conclusion = match verdict {
            QaVerdict::Passed => "success",
            QaVerdict::Failed => "failure",
            QaVerdict::Blocked => "action_required",
            QaVerdict::Inconclusive => "neutral",
        };
        let external_id = format!(
            "foreman-visual-default:v1:{}:{}:{}",
            config.pr, head, config.policy_digest
        );
        let _: serde_json::Value = self
            .github
            .post(
                token,
                &format!("/repos/{repo}/check-runs"),
                &json!({
                    "name": name, "head_sha": head, "external_id": external_id,
                    "status": "completed", "conclusion": conclusion,
                    "output": {"title": name, "summary": verdict.as_str(), "text": outcome.check_text()},
                }),
                RequestOptions::default(),
            )
            .await?;
        drop(publishing);
        if let Some(recorder) = &self.recorder {
            recorder.published();
        }
        Ok(())
    }
}

fn scenario_lines(scenarios: &[VisualDefaultScenario]) -> String {
    let mut body = String::new();
    for scenario in scenarios {
        let verdict = match scenario.verdict {
            VisualScenarioVerdict::Passed => "passed",
            VisualScenarioVerdict::Failed => "failed",
            VisualScenarioVerdict::Blocked => "blocked",
            VisualScenarioVerdict::Inconclusive => "inconclusive",
        };
        let run = &scenario.run[..scenario.run.floor_char_boundary(MAX_CHECK_BODY_BYTES)];
        let _ = writeln!(body, "{}: {verdict} (run {run})", scenario.scenario);
        if body.len() > MAX_CHECK_BODY_BYTES {
            break;
        }
    }
    body
}

fn fenced_text(mut body: String) -> String {
    const TRUNCATED: &str = "\n… (truncated)";
    if body.len() > MAX_CHECK_BODY_BYTES {
        body.truncate(body.floor_char_boundary(MAX_CHECK_BODY_BYTES - TRUNCATED.len()));
        body.push_str(TRUNCATED);
    }
    let longest_run = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest_run + 1).max(3));
    format!("{fence}\n{}\n{fence}", body.trim_end_matches('\n'))
}
