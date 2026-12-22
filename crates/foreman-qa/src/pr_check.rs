use std::future::Future;
use std::pin::Pin;

use std::time::{Duration, Instant};

use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use foreman_protocol::diag::VisualState;
use foreman_store::{
    PrCheckClaimOutcome, PrCheckClaimRequest, PrCheckConclusion, PrCheckPubStatus, PrCheckRecord,
    PrCheckState, Store,
};
use serde::{Deserialize, Serialize};

use crate::error::{QaError, QaResult};
use crate::github_evidence::{IdResp, PullHeadResponse, validate_pr_head, validate_sha_field};

/// Dyn-compatible boxed future alias used by [`CaptureExecutor`] and [`crate::pipeline::VisionAssessor`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Distinguishes PR-check runs from visual QA screen captures and base-commit replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureWorkKind {
    PrCheck,
    ScreenHead,
    ScreenBase,
}

/// Request delivered to a [`CaptureExecutor`] (implemented by `foreman-diagd` client).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub repo: String,
    pub pr: u64,
    pub commit_sha: String,
    pub scenario_id: String,
    pub viewport_key: String,
    pub command: Vec<String>,
    pub timeout_secs: u64,
    pub work_kind: CaptureWorkKind,
    #[serde(default)]
    pub recipe_path: Option<String>,
    #[serde(default)]
    pub recipe_revision: Option<String>,
    #[serde(default)]
    pub check_id: Option<String>,
    #[serde(default)]
    pub state: Option<VisualState>,
    #[serde(default)]
    pub steps: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub viewport_width: Option<u32>,
    #[serde(default)]
    pub viewport_height: Option<u32>,
    #[serde(default)]
    pub device_scale_factor: Option<f64>,
    #[serde(default)]
    pub app_origin: Option<String>,
}

/// Result returned by a [`CaptureExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub screenshot_png: Option<Vec<u8>>,
    pub measurements_json: Option<String>,
    pub stdout_summary: String,
    pub artifacts_dir: Option<String>,
}

/// Executor abstraction for sandboxed diagnostic/capture workloads.
pub trait CaptureExecutor: Send + Sync {
    fn execute_capture<'a>(
        &'a self,
        request: &'a CaptureRequest,
    ) -> BoxFuture<'a, QaResult<CaptureOutput>>;
}

/// Execution mode for [`run_pr_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrCheckRunMode {
    /// Validates config, policy, and target head without mutating SQLite, GitHub, or running commands.
    DryRun,
    /// Claims SQLite slot, publishes in-progress check run, executes command once, and completes check.
    Live,
}

/// Input parameters for [`run_pr_check`].
#[derive(Debug, Clone)]
pub struct PrCheckRequest {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub check_name: String,
    pub round: u32,
    pub run_id: String,
    pub config_commit: String,
    pub config_digest: String,
    pub dep_manifest_hash: Option<String>,
    pub command: Vec<String>,
    pub timeout_secs: u64,
    pub mode: PrCheckRunMode,
    pub now_unix: i64,
}

/// Discriminated outcome of [`run_pr_check`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PrCheckOutcome {
    Previewed {
        config_digest: String,
        head_sha: String,
    },
    SkippedAlreadyRunning {
        existing_run_id: String,
    },
    SkippedAlreadyVerified {
        existing_run_id: String,
    },
    StaleHead {
        expected_head_sha: String,
        observed_head_sha: String,
    },
    Completed {
        run_id: String,
        check_run_id: u64,
        conclusion: PrCheckConclusion,
        verified: bool,
        reasons: Vec<String>,
    },
}

#[derive(Serialize)]
struct CreateCheckRunBody<'a> {
    name: &'a str,
    head_sha: &'a str,
    external_id: String,
    status: &'static str,
    output: CheckRunOutputBody,
}

#[derive(Serialize)]
struct UpdateCheckRunBody {
    status: &'static str,
    conclusion: &'static str,
    output: CheckRunOutputBody,
}

#[derive(Serialize)]
struct CheckRunOutputBody {
    title: String,
    summary: String,
}

/// Runs a single-pass PR check against `(repo, pr, head_sha)`.
///
/// Guarantees that any failure after claiming the SQLite slot transitions the owned row via
/// fenced [`Store::update_pr_check_for_run`] to [`PrCheckState::Interrupted`] (never leaving
/// `running` stuck permanently), and only records `pub_status = Completed` and `verified = true`
/// after GitHub's completion `PATCH` succeeds.
pub async fn run_pr_check(
    store: &Store,
    github: &GitHubClient,
    token: &SecretString,
    executor: &dyn CaptureExecutor,
    req: &PrCheckRequest,
) -> QaResult<PrCheckOutcome> {
    let started = Instant::now();
    PrCheckRun {
        store,
        github,
        token,
        executor,
        elapsed: &|| started.elapsed(),
    }
    .run(req)
    .await
}

struct PrCheckRun<'a> {
    store: &'a Store,
    github: &'a GitHubClient,
    token: &'a SecretString,
    executor: &'a dyn CaptureExecutor,
    elapsed: &'a (dyn Fn() -> Duration + Sync),
}

fn validate_request(req: &PrCheckRequest) -> QaResult<()> {
    for (field, value) in [
        ("config_digest", req.config_digest.as_str()),
        ("check_name", req.check_name.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(QaError::InvalidInput {
                field,
                detail: format!("{field} must not be empty"),
            });
        }
    }
    if req
        .command
        .first()
        .is_none_or(|command| command.trim().is_empty())
    {
        return Err(QaError::InvalidInput {
            field: "command",
            detail: "command must contain an executable".to_owned(),
        });
    }
    Ok(())
}

impl PrCheckRun<'_> {
    async fn run(&self, req: &PrCheckRequest) -> QaResult<PrCheckOutcome> {
        let (repo, head_sha) = validate_pr_head(&req.repo, req.pr, &req.head_sha)?;
        let config_commit = validate_sha_field("config_commit", &req.config_commit)?;
        validate_request(req)?;

        let current_head = self.current_head(repo.as_str(), req.pr).await?;
        if !current_head.eq_ignore_ascii_case(&head_sha) {
            return Ok(PrCheckOutcome::StaleHead {
                expected_head_sha: head_sha,
                observed_head_sha: current_head,
            });
        }
        if req.mode == PrCheckRunMode::DryRun {
            return Ok(PrCheckOutcome::Previewed {
                config_digest: req.config_digest.clone(),
                head_sha,
            });
        }

        let claim = self
            .store
            .claim_pr_check(PrCheckClaimRequest {
                repo: repo.as_str().to_owned(),
                pr: req.pr,
                head_sha,
                name: req.check_name.clone(),
                round: req.round,
                run_id: req.run_id.clone(),
                config_commit,
                config_digest: req.config_digest.clone(),
                dep_manifest_hash: req.dep_manifest_hash.clone(),
                started_at: req.now_unix,
            })
            .await?;
        let mut record = match claim {
            PrCheckClaimOutcome::AlreadyRunning(existing) => {
                return Ok(PrCheckOutcome::SkippedAlreadyRunning {
                    existing_run_id: existing.run_id,
                });
            }
            PrCheckClaimOutcome::AlreadyVerified(existing) => {
                return Ok(PrCheckOutcome::SkippedAlreadyVerified {
                    existing_run_id: existing.run_id,
                });
            }
            PrCheckClaimOutcome::Claimed(record) => record,
        };

        match self.execute(req, &mut record).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                self.interrupt(&mut record, req, &error).await;
                Err(error)
            }
        }
    }

    async fn current_head(&self, repo: &str, pr: u64) -> QaResult<String> {
        let current: PullHeadResponse = self
            .github
            .get(
                self.token,
                &format!("/repos/{repo}/pulls/{pr}"),
                RequestOptions::with_priority(Priority::Normal),
            )
            .await?;
        Ok(current.head.sha)
    }

    fn set_ended_at(&self, record: &mut PrCheckRecord) -> Duration {
        let elapsed = (self.elapsed)();
        let seconds = i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX);
        record.ended_at = Some(record.started_at.saturating_add(seconds));
        elapsed
    }

    async fn execute(
        &self,
        req: &PrCheckRequest,
        record: &mut PrCheckRecord,
    ) -> QaResult<PrCheckOutcome> {
        let check_run: IdResp = self
            .github
            .post(
                self.token,
                &format!("/repos/{}/check-runs", record.repo),
                &CreateCheckRunBody {
                    name: &req.check_name,
                    head_sha: &record.head_sha,
                    external_id: format!("pair-pr-check:v1:{}:{}", req.pr, record.head_sha),
                    status: "in_progress",
                    output: CheckRunOutputBody {
                        title: format!("{} running", req.check_name),
                        summary: format!(
                            "Run {} (attempt {}) in progress.",
                            req.run_id, record.attempt
                        ),
                    },
                },
                RequestOptions::with_priority(Priority::Normal),
            )
            .await?;
        record.check_run_id = Some(check_run.id);
        record.pub_status = PrCheckPubStatus::InProgress;
        self.store.update_pr_check_for_run(record.clone()).await?;

        let output = self
            .executor
            .execute_capture(&CaptureRequest {
                repo: record.repo.clone(),
                pr: req.pr,
                commit_sha: record.head_sha.clone(),
                scenario_id: req.check_name.clone(),
                viewport_key: "pr-check".to_owned(),
                command: req.command.clone(),
                timeout_secs: req.timeout_secs,
                work_kind: CaptureWorkKind::PrCheck,
                recipe_path: None,
                recipe_revision: None,
                check_id: None,
                state: None,
                steps: None,
                viewport_width: None,
                viewport_height: None,
                device_scale_factor: None,
                app_origin: None,
            })
            .await?;

        let observed_head = self.current_head(&record.repo, req.pr).await?;
        if !observed_head.eq_ignore_ascii_case(&record.head_sha) {
            return self.supersede(record, check_run.id, observed_head).await;
        }
        self.complete(record, check_run.id, output).await
    }

    async fn update_check(
        &self,
        repo: &str,
        id: u64,
        conclusion: PrCheckConclusion,
        output: CheckRunOutputBody,
    ) -> QaResult<()> {
        self.github
            .patch::<_, serde_json::Value>(
                self.token,
                &format!("/repos/{repo}/check-runs/{id}"),
                &UpdateCheckRunBody {
                    status: "completed",
                    conclusion: conclusion.as_str(),
                    output,
                },
                RequestOptions::with_priority(Priority::Normal),
            )
            .await?;
        Ok(())
    }

    async fn supersede(
        &self,
        record: &mut PrCheckRecord,
        check_run_id: u64,
        observed_head_sha: String,
    ) -> QaResult<PrCheckOutcome> {
        record.state = PrCheckState::Interrupted;
        record.conclusion = Some(PrCheckConclusion::Failure);
        record.verified = false;
        record.reasons_json = serde_json::to_string(&["pr_head_moved"])?;
        self.set_ended_at(record);
        self.store.update_pr_check_for_run(record.clone()).await?;
        self.update_check(
            &record.repo,
            check_run_id,
            PrCheckConclusion::Failure,
            CheckRunOutputBody {
                title: format!("{} superseded", record.name),
                summary: format!(
                    "PR head moved from {} to {observed_head_sha} during execution.",
                    record.head_sha
                ),
            },
        )
        .await?;
        record.pub_status = PrCheckPubStatus::Completed;
        self.store.update_pr_check_for_run(record.clone()).await?;
        Ok(PrCheckOutcome::StaleHead {
            expected_head_sha: record.head_sha.clone(),
            observed_head_sha,
        })
    }

    async fn complete(
        &self,
        record: &mut PrCheckRecord,
        check_run_id: u64,
        output: CaptureOutput,
    ) -> QaResult<PrCheckOutcome> {
        let (conclusion, reasons) = match (output.timed_out, output.exit_code) {
            (true, _) => (
                PrCheckConclusion::TimedOut,
                vec!["command_timed_out".to_owned()],
            ),
            (false, 0) => (PrCheckConclusion::Success, Vec::new()),
            (false, code) => (
                PrCheckConclusion::Failure,
                vec![format!("command_exited_{code}")],
            ),
        };
        let duration = self.set_ended_at(record);
        record.result_json = Some(serde_json::to_string(&serde_json::json!({
            "exit_code": output.exit_code,
            "timed_out": output.timed_out,
            "stdout_summary": output.stdout_summary,
            "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        }))?);
        record.state = PrCheckState::Finished;
        record.conclusion = Some(conclusion);
        record.verified = false;
        record.reasons_json = serde_json::to_string(&reasons)?;
        self.store.update_pr_check_for_run(record.clone()).await?;

        self.update_check(
            &record.repo,
            check_run_id,
            conclusion,
            CheckRunOutputBody {
                title: format!("{}: {}", record.name, conclusion.as_str()),
                summary: if output.stdout_summary.is_empty() {
                    format!("Completed with conclusion {}", conclusion.as_str())
                } else {
                    output.stdout_summary
                },
            },
        )
        .await?;
        record.pub_status = PrCheckPubStatus::Completed;
        record.verified = conclusion == PrCheckConclusion::Success;
        self.store.update_pr_check_for_run(record.clone()).await?;
        Ok(PrCheckOutcome::Completed {
            run_id: record.run_id.clone(),
            check_run_id,
            conclusion,
            verified: record.verified,
            reasons,
        })
    }

    async fn interrupt(&self, record: &mut PrCheckRecord, req: &PrCheckRequest, error: &QaError) {
        record.state = PrCheckState::Interrupted;
        record.conclusion = Some(PrCheckConclusion::Failure);
        record.verified = false;
        let summary = error.to_string();
        record.reasons_json =
            serde_json::to_string(&[&summary]).unwrap_or_else(|_| "[]".to_owned());
        self.set_ended_at(record);
        if let Some(id) = record.check_run_id
            && self
                .update_check(
                    &record.repo,
                    id,
                    PrCheckConclusion::Failure,
                    CheckRunOutputBody {
                        title: format!("{} interrupted", req.check_name),
                        summary,
                    },
                )
                .await
                .is_ok()
        {
            record.pub_status = PrCheckPubStatus::Completed;
        }
        let _ = self.store.update_pr_check_for_run(record.clone()).await;
    }
}

#[cfg(test)]
mod tests;
