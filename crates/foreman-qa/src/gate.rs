//! Visual QA gate evaluation (3 distinct App IDs fail-closed) and `pair-qa-gate:v1` check publishing.

use std::collections::BTreeSet;

use foreman_git::{RepoSlug, validate_commit_sha};
use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use foreman_store::QaClassification;
use serde::{Deserialize, Serialize};

use crate::error::{QaError, QaResult};
use crate::github_evidence::{IdResp, validate_pr_head, validate_sha_field};
use crate::publish::{is_hex_64, parse_qa_review_body, validate_evidence_repo};
use crate::vision::QaVerdict;

/// The 3 distinct GitHub App IDs required to enforce visual QA separation of duties.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppIdentities {
    pub qa_app_id: u64,
    pub reviewer_app_id: u64,
    pub foreman_app_id: u64,
}

impl AppIdentities {
    /// Fails closed unless all 3 App IDs are non-zero and pairwise distinct.
    pub fn validate(&self) -> QaResult<()> {
        if self.qa_app_id == 0 || self.reviewer_app_id == 0 || self.foreman_app_id == 0 {
            return Err(QaError::AppIdentityCollision(format!(
                "all App IDs must be positive (qa={}, reviewer={}, foreman={})",
                self.qa_app_id, self.reviewer_app_id, self.foreman_app_id
            )));
        }
        if self.qa_app_id == self.reviewer_app_id
            || self.qa_app_id == self.foreman_app_id
            || self.reviewer_app_id == self.foreman_app_id
        {
            return Err(QaError::AppIdentityCollision(format!(
                "App IDs must be pairwise distinct (qa={}, reviewer={}, foreman={})",
                self.qa_app_id, self.reviewer_app_id, self.foreman_app_id
            )));
        }
        Ok(())
    }
}

/// Discriminated evidence read-back verification status supplied to [`evaluate_qa_gate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EvidenceVerification {
    Verified { commit: String, file_count: usize },
    Unverified { reason: String },
}

/// Discriminated conclusion of the `Visual QA` gate check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum GateConclusion {
    Success,
    Failure,
    InProgress,
    ActionRequired,
}

impl GateConclusion {
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    pub const fn check_status(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Success | Self::Failure | Self::ActionRequired => "completed",
        }
    }

    pub const fn github_conclusion(self) -> Option<&'static str> {
        match self {
            Self::InProgress => None,
            Self::Success => Some("success"),
            Self::Failure => Some("failure"),
            Self::ActionRequired => Some("action_required"),
        }
    }
}

/// Visual classification attestation authored by the Foreman App.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualAttestation {
    pub head_sha: String,
    pub base_sha: String,
    pub classification: QaClassification,
    pub policy_digest: String,
    pub obligations: Vec<String>,
    pub override_policy_digest: Option<String>,
    pub delegated: bool,
    pub author_app_id: u64,
    pub external_id: String,
}

impl VisualAttestation {
    pub fn is_current_non_ui(
        &self,
        foreman_app_id: u64,
        pr: u64,
        head_sha: &str,
        base_sha: &str,
    ) -> bool {
        self.classification == QaClassification::NonUi
            && self.matches_head(foreman_app_id, pr, head_sha, base_sha)
    }

    /// Matches the trusted App and the pull request's pinned head and base.
    pub fn matches_head(
        &self,
        foreman_app_id: u64,
        pr: u64,
        head_sha: &str,
        base_sha: &str,
    ) -> bool {
        let expected_ext = format!(
            "foreman-visual-attest:v1:{pr}:{}",
            head_sha.to_ascii_lowercase()
        );
        self.author_app_id == foreman_app_id
            && self.external_id.eq_ignore_ascii_case(&expected_ext)
            && self.head_sha.eq_ignore_ascii_case(head_sha)
            && self.base_sha.eq_ignore_ascii_case(base_sha)
    }

    pub(crate) fn has_valid_policy_override(&self) -> bool {
        self.classification == QaClassification::Ui
            && is_hex_64(&self.policy_digest)
            && self
                .override_policy_digest
                .as_deref()
                .is_some_and(|digest| is_hex_64(digest) && digest == self.policy_digest)
    }
}

/// Summary of the `Pair review` check run authored by the Reviewer App.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairReviewCheckSummary {
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub author_app_id: u64,
}

impl PairReviewCheckSummary {
    pub fn is_approved_for(&self, reviewer_app_id: u64, head_sha: &str) -> bool {
        self.author_app_id == reviewer_app_id
            && self.head_sha.eq_ignore_ascii_case(head_sha)
            && self.status == "completed"
            && self.conclusion.as_deref() == Some("success")
    }
}

/// Summary of one GitHub PR review read during gate evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaReviewSummary {
    pub id: u64,
    pub commit_id: String,
    pub state: String,
    pub body: String,
    pub author_app_id: u64,
}

pub(crate) fn filter_live_qa_reviews<'a>(
    reviews: &'a [QaReviewSummary],
    qa_app_id: u64,
    head_sha: &str,
) -> Vec<&'a QaReviewSummary> {
    reviews
        .iter()
        .filter(|r| {
            r.author_app_id == qa_app_id
                && r.commit_id.eq_ignore_ascii_case(head_sha)
                && r.state != "DISMISSED"
                && r.state != "PENDING"
                && r.body
                    .to_ascii_lowercase()
                    .contains("<!-- pair-qa-review:v1 ")
        })
        .collect()
}

/// Input to [`evaluate_qa_gate`].
#[derive(Debug, Clone)]
pub struct GateEvaluationInput {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub app_identities: AppIdentities,
    pub evidence_repo: String,
    pub attestation: Option<VisualAttestation>,
    pub pair_review_check: Option<PairReviewCheckSummary>,
    pub qa_reviews: Vec<QaReviewSummary>,
    pub evidence_verification: EvidenceVerification,
}

/// Settled gate evaluation ready to publish as `Visual QA` (`pair-qa-gate:v1:<pr>:<head>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateEvaluation {
    pub head_sha: String,
    pub conclusion: GateConclusion,
    pub reasons: Vec<String>,
    pub external_id: String,
}

/// Evaluates the `Visual QA` gate deterministically.
///
/// Fails closed immediately if:
/// - any two of `(qa_app_id, reviewer_app_id, foreman_app_id)` collide or are zero;
/// - `evidence_repo` is invalid or matches `product_repo` case-insensitively;
/// - `pr == 0`, or `head_sha`/`base_sha` are not valid 40-hex SHAs.
pub fn evaluate_qa_gate(input: &GateEvaluationInput) -> QaResult<GateEvaluation> {
    input.app_identities.validate()?;
    validate_evidence_repo(&input.evidence_repo, &input.repo)?;
    let (repo_slug, head_sha) = validate_pr_head(&input.repo, input.pr, &input.head_sha)?;
    let base_sha = validate_sha_field("base_sha", &input.base_sha)?;
    let external_id = format!("pair-qa-gate:v1:{}:{head_sha}", input.pr);

    let finish = |conclusion: GateConclusion, reasons: Vec<String>| {
        Ok(GateEvaluation {
            head_sha: head_sha.clone(),
            conclusion,
            reasons,
            external_id: external_id.clone(),
        })
    };
    let att = match current_attestation(input, &head_sha, &base_sha) {
        Ok(att) => att,
        Err((conclusion, reason)) => return finish(conclusion, vec![reason.to_owned()]),
    };
    let (conclusion, reasons) = evaluate_required_review(input, repo_slug.as_str(), &head_sha, att);
    finish(conclusion, reasons)
}

fn current_attestation<'a>(
    input: &'a GateEvaluationInput,
    head: &str,
    base: &str,
) -> Result<&'a VisualAttestation, (GateConclusion, &'static str)> {
    let att = input
        .attestation
        .as_ref()
        .ok_or((GateConclusion::InProgress, "visual_classification_missing"))?;
    if !att.matches_head(input.app_identities.foreman_app_id, input.pr, head, base) {
        return Err((
            GateConclusion::ActionRequired,
            "visual_attestation_invalid_or_stale",
        ));
    }
    let outcome = match att.classification {
        QaClassification::NonUi => (GateConclusion::Success, "non_ui_classification"),
        QaClassification::Unknown if att.delegated => {
            (GateConclusion::Success, "delegated_acceptance_only")
        }
        QaClassification::Unknown => (
            GateConclusion::ActionRequired,
            "visual_classification_unknown",
        ),
        _ if att.has_valid_policy_override() => (GateConclusion::Success, "visual_policy_override"),
        _ if att.obligations.is_empty() => (GateConclusion::ActionRequired, "qa_obligations_empty"),
        _ => return Ok(att),
    };
    Err(outcome)
}

fn evaluate_required_review(
    input: &GateEvaluationInput,
    repo: &str,
    head_sha: &str,
    att: &VisualAttestation,
) -> (GateConclusion, Vec<String>) {
    let mut reasons = Vec::new();
    let pair_review_ok = match &input.pair_review_check {
        Some(check) if check.is_approved_for(input.app_identities.reviewer_app_id, head_sha) => {
            true
        }
        Some(check)
            if check.author_app_id == input.app_identities.reviewer_app_id
                && check.head_sha.eq_ignore_ascii_case(head_sha)
                && check.status != "completed" =>
        {
            reasons.push("pair_review_in_progress".to_owned());
            false
        }
        _ => {
            reasons.push("pair_review_not_approved".to_owned());
            false
        }
    };

    let live_qa_reviews =
        filter_live_qa_reviews(&input.qa_reviews, input.app_identities.qa_app_id, head_sha);

    if live_qa_reviews.is_empty() {
        reasons.push("qa_review_missing".to_owned());
        return (GateConclusion::InProgress, reasons);
    }
    if live_qa_reviews.len() > 1 {
        reasons.push("multiple_live_qa_reviews".to_owned());
        return (GateConclusion::Failure, reasons);
    }

    let review = live_qa_reviews[0];
    let Some(parsed) = parse_qa_review_body(&review.body, repo, input.pr, head_sha, &review.state)
    else {
        reasons.push("qa_review_receipt_invalid".to_owned());
        return (GateConclusion::Failure, reasons);
    };

    let covered: BTreeSet<&str> = parsed.rounds.iter().map(|r| r.review_id.as_str()).collect();
    if att
        .obligations
        .iter()
        .any(|ob| !covered.contains(ob.as_str()))
    {
        reasons.push("qa_obligations_incomplete".to_owned());
        return (GateConclusion::InProgress, reasons);
    }

    if let Some(reason) = evidence_failure(
        &input.evidence_verification,
        parsed.evidence_commit.as_deref(),
    ) {
        reasons.push(reason);
        return (GateConclusion::Failure, reasons);
    }

    let conclusion = match parsed.verdict {
        QaVerdict::Passed if pair_review_ok => GateConclusion::Success,
        QaVerdict::Passed => {
            if reasons.iter().any(|r| r == "pair_review_in_progress") {
                GateConclusion::InProgress
            } else {
                GateConclusion::Failure
            }
        }
        QaVerdict::Failed => {
            reasons.push("qa_verdict_failed".to_owned());
            GateConclusion::Failure
        }
        QaVerdict::Blocked | QaVerdict::Inconclusive => {
            reasons.push(format!("qa_verdict_{}", parsed.verdict.as_str()));
            GateConclusion::ActionRequired
        }
    };

    (conclusion, reasons)
}

fn evidence_failure(
    evidence: &EvidenceVerification,
    reviewed_commit: Option<&str>,
) -> Option<String> {
    match evidence {
        EvidenceVerification::Unverified { reason } => {
            Some(format!("evidence_readback_unverified:{reason}"))
        }
        EvidenceVerification::Verified { commit, file_count } => {
            let Ok(canonical) = validate_commit_sha(commit) else {
                return Some("evidence_commit_invalid".to_owned());
            };
            (*file_count == 0
                || reviewed_commit.is_none_or(|commit| !commit.eq_ignore_ascii_case(&canonical)))
            .then(|| "evidence_commit_mismatch".to_owned())
        }
    }
}

#[derive(Serialize)]
struct GateCheckPayload<'a> {
    name: &'static str,
    head_sha: &'a str,
    external_id: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<&'static str>,
    output: GateCheckOutput,
}

#[derive(Serialize)]
struct GateCheckOutput {
    title: String,
    summary: String,
    text: String,
}

/// Publishes the `Visual QA` check run (`pair-qa-gate:v1:<pr>:<head>`) to GitHub.
pub async fn publish_qa_gate_check(
    client: &GitHubClient,
    token: &SecretString,
    repo: &str,
    eval: &GateEvaluation,
) -> QaResult<u64> {
    let repo_slug = RepoSlug::parse(repo).map_err(|err| QaError::InvalidInput {
        field: "repo",
        detail: err.to_string(),
    })?;
    let payload = GateCheckPayload {
        name: "Visual QA",
        head_sha: &eval.head_sha,
        external_id: &eval.external_id,
        status: eval.conclusion.check_status(),
        conclusion: eval.conclusion.github_conclusion(),
        output: gate_check_output(eval)?,
    };

    let resp: IdResp = client
        .post(
            token,
            &format!("/repos/{}/check-runs", repo_slug.as_str()),
            &payload,
            RequestOptions::with_priority(Priority::Normal),
        )
        .await?;

    Ok(resp.id)
}

pub async fn update_qa_gate_check(
    client: &GitHubClient,
    token: &SecretString,
    repo: &str,
    id: u64,
    eval: &GateEvaluation,
) -> QaResult<()> {
    let repo_slug = RepoSlug::parse(repo).map_err(|err| QaError::InvalidInput {
        field: "repo",
        detail: err.to_string(),
    })?;
    let _: IdResp = client
        .patch(
            token,
            &format!("/repos/{repo_slug}/check-runs/{id}"),
            &serde_json::json!({
                "status": eval.conclusion.check_status(),
                "conclusion": eval.conclusion.github_conclusion(),
                "output": gate_check_output(eval)?,
            }),
            RequestOptions::with_priority(Priority::Normal),
        )
        .await?;
    Ok(())
}

fn gate_check_output(eval: &GateEvaluation) -> QaResult<GateCheckOutput> {
    let json = serde_json::to_string(eval)?;
    let summary = if eval.reasons.is_empty() {
        "All attested visual obligations are verified.".to_owned()
    } else {
        eval.reasons.join("; ")
    };
    Ok(GateCheckOutput {
        title: format!("Visual QA: {}", eval.conclusion.as_str()),
        summary,
        text: format!("<!-- pair-qa-gate:v1 -->\n{json}"),
    })
}
