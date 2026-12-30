use foreman_protocol::diag::{PrCheckConclusion, PrCheckVerification};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{CheckRun, GitHubGateway};

use super::PullKey;
use super::policy::revalidate;
use super::state::RetryBackoff;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct CheckPublication {
    pub(super) name: String,
    pub(super) app_id: u64,
    pub(super) config_commit: String,
    pub(super) default_branch: String,
    pub(super) round: u64,
    pub(super) attempt: u64,
    pub(super) check_run_id: Option<u64>,
    pub(super) delivery: Delivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retry: Option<RetryBackoff>,
}

impl CheckPublication {
    pub(super) fn pending(&self) -> bool {
        matches!(self.delivery, Delivery::PendingPublication(_))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Delivery {
    InProgress,
    PendingPublication(Report),
    PublishedConclusion(PrCheckConclusion),
    Retired,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) enum Report {
    Held(String),
    Verified(VerifiedResult),
}

impl Report {
    pub(super) fn held(reason: &str) -> Self {
        Self::Held(reason.to_owned())
    }

    pub(super) fn conclusion(&self) -> Option<PrCheckConclusion> {
        match self {
            Self::Held(_) => None,
            Self::Verified(result) => Some(result.conclusion),
        }
    }

    pub(super) fn refresh_conclusion(&mut self) {
        if let Self::Verified(result) = self {
            result.conclusion = PrCheckConclusion::for_validation(
                result.exit_code,
                result.timed_out,
                result.clean_after,
            );
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct VerifiedResult {
    conclusion: PrCheckConclusion,
    finished_at: String,
    exit_code: i32,
    timed_out: bool,
    clean_after: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RunResponse {
    pub(super) job_id: String,
    exit_code: i32,
    timed_out: bool,
    pub(super) verification: Option<PrCheckVerification>,
}

impl RunResponse {
    pub(super) fn verified(&self) -> Option<VerifiedResult> {
        let facts = self.verification.as_ref()?;
        if !facts.verified
            || !facts.cleanup_ok
            || facts.clean_before != Some(true)
            || facts.error_code.is_some()
        {
            return None;
        }
        let clean_after = facts.clean_after?;
        let finished_at = facts.finished_at.as_ref()?;
        let timestamp = chrono::DateTime::parse_from_rfc3339(finished_at).ok()?;
        let conclusion =
            PrCheckConclusion::for_validation(self.exit_code, self.timed_out, clean_after);
        (facts.conclusion == Some(conclusion) && timestamp.offset().local_minus_utc() == 0).then(
            || VerifiedResult {
                conclusion,
                finished_at: finished_at.clone(),
                exit_code: self.exit_code,
                timed_out: self.timed_out,
                clean_after,
                signal: facts.signal,
            },
        )
    }

    /// Whether the run claims a verified result that is missing or contradicts itself.
    pub(super) fn is_contradictory(&self) -> bool {
        let claims = self
            .verification
            .as_ref()
            .is_some_and(|facts| facts.verified && facts.cleanup_ok && facts.error_code.is_none());
        claims && self.verified().is_none()
    }

    pub(super) fn error_code(&self) -> Option<&str> {
        self.verification.as_ref()?.error_code.as_deref()
    }
}

pub(super) struct Publisher<'a> {
    github: &'a GitHubGateway<'a>,
    key: &'a PullKey,
    head: &'a str,
    check: &'a CheckPublication,
    external_id: String,
    existing: Option<CheckRun>,
    competing_app: Option<u64>,
}

impl<'a> Publisher<'a> {
    pub(super) async fn read(
        github: &'a GitHubGateway<'a>,
        key: &'a PullKey,
        head: &'a str,
        check: &'a CheckPublication,
    ) -> ForemandResult<Self> {
        if github.foreman_app_id()? != check.app_id {
            return Err(ForemandError::Plan(
                "Foreman App identity changed during PR check".into(),
            ));
        }
        let external_id = format!("foreman-pr-check:v1:{}:{head}:{}", key.pr, check.round);
        let runs = github.all_commit_check_runs(head).await?;
        let competing_app = runs
            .iter()
            .filter(|run| run.name.as_deref() == Some(&check.name))
            .filter_map(|run| run.app.as_ref()?.id)
            .find(|&id| id != check.app_id);
        let mut matching = runs
            .into_iter()
            .filter(|run| matches_identity(run, check, head, &external_id));
        let existing = match check.check_run_id {
            Some(id) => Some(matching.find(|run| run.id == Some(id)).ok_or_else(|| {
                ForemandError::Plan(format!("PR check run {id} identity could not be verified"))
            })?),
            None => matching.max_by_key(|run| run.id),
        };
        Ok(Self {
            github,
            key,
            head,
            check,
            external_id,
            existing,
            competing_app,
        })
    }

    pub(super) async fn target_is_current(&self, report: &Report) -> ForemandResult<bool> {
        if report.conclusion().is_none() {
            return Ok(true);
        }
        revalidate(self.github, self.key, self.head, &self.check.default_branch).await
    }

    pub(super) async fn publish(self, report: &Report) -> ForemandResult<Option<u64>> {
        let existing = self.existing.as_ref();
        let conclusion = report.conclusion().map(PrCheckConclusion::as_str);
        if let Some(run) = existing.filter(|run| run.status.as_deref() == Some("completed")) {
            if conclusion.is_some() && run.conclusion.as_deref() == conclusion {
                return Ok(run.id);
            }
            warn!(repo = %self.key.repo, pr = self.key.pr, head = self.head, id = ?run.id, "refusing to reopen a completed PR check run");
            return Ok(None);
        }
        if existing.is_some_and(|run| {
            !matches!(run.status.as_deref(), Some("queued" | "in_progress"))
                || run.conclusion.is_some()
        }) {
            return Err(ForemandError::Plan(
                "PR check run has an unexpected status".into(),
            ));
        }
        let status = if conclusion.is_some() {
            "completed"
        } else {
            "in_progress"
        };
        let mut payload = self.payload(report, status)?;
        let expected_id = existing.and_then(|run| run.id);
        let written = if let Some(id) = expected_id {
            self.github.update_check_run(id, payload).await?
        } else {
            payload["head_sha"] = json!(self.head);
            self.github.create_check_run(payload).await?
        };
        if !matches_identity(&written, self.check, self.head, &self.external_id)
            || expected_id.is_some_and(|id| written.id != Some(id))
            || written.status.as_deref() != Some(status)
            || written.conclusion.as_deref() != conclusion
        {
            return Err(ForemandError::Plan(
                "PR check run write could not be verified".into(),
            ));
        }
        Ok(written.id)
    }

    fn payload(&self, report: &Report, status: &str) -> ForemandResult<Value> {
        let mut reasons = Vec::new();
        let title = match report {
            Report::Held(reason) => {
                reasons.push(reason.clone());
                format!("Not verified: {reason}")
            }
            Report::Verified(result) => {
                if result.timed_out {
                    reasons.push("validation command timed out".into());
                } else if let Some(signal) = result.signal {
                    reasons.push(format!("validation command terminated by signal {signal}"));
                } else if result.exit_code != 0 {
                    reasons.push(format!(
                        "validation command exited with status {}",
                        result.exit_code
                    ));
                }
                if !result.clean_after {
                    reasons.push("diagnostic checkout changed during validation".into());
                }
                format!("Local PR check: {}", result.conclusion.as_str())
            }
        };
        if let Some(app) = self.competing_app {
            reasons.push(format!(
                "GitHub App {app} also reported this check name. Only Foreman App results count.",
            ));
        }
        let mut summary = json!({
            "head": self.head, "attempt": self.check.attempt, "round": self.check.round,
            "config_commit": self.check.config_commit, "verified": report.conclusion().is_some(), "reasons": reasons,
        });
        if let Report::Verified(result) = report {
            summary["result"] = serde_json::to_value(result)?;
        }
        let summary = serde_json::to_string_pretty(&summary)?;
        if summary.len() > 60_000 {
            return Err(ForemandError::Plan(
                "PR check summary exceeds its size limit".into(),
            ));
        }
        let mut payload = json!({
            "name": self.check.name, "external_id": self.external_id, "status": status,
            "output": { "title": title, "summary": summary },
        });
        if let Report::Verified(result) = report {
            payload["conclusion"] = json!(result.conclusion);
            payload["completed_at"] = json!(result.finished_at);
        }
        Ok(payload)
    }
}

fn matches_identity(
    run: &CheckRun,
    check: &CheckPublication,
    head: &str,
    external_id: &str,
) -> bool {
    run.name.as_deref() == Some(&check.name)
        && run.head_sha.as_deref() == Some(head)
        && run.external_id.as_deref() == Some(external_id)
        && run
            .app
            .as_ref()
            .is_some_and(|app| app.id == Some(check.app_id))
        && run.id.is_some_and(|id| id > 0)
}
