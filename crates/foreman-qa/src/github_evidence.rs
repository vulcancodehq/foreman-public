//! GitHub evidence helpers accept the product repository's QA App token or the evidence repository's evidence App token.

mod persisted;
mod readback;

pub use persisted::{PersistedEvidenceRequest, verify_persisted_evidence_readback_with};
pub use readback::verify_evidence_readback;
pub(crate) use readback::{EvidenceRef, list_evidence_dirs};

use std::collections::BTreeMap;

use foreman_git::{RepoSlug, validate_commit_sha};
use foreman_github::auth::is_valid_app_slug;
use foreman_github::{GitHubClient, PaginatedGetRequest, Priority, RequestOptions, SecretString};
use foreman_store::{QaClassification, QaRunVerdict};
use serde::Deserialize;

use crate::error::{QaError, QaResult};
use crate::gate::{
    AppIdentities, GateConclusion, PairReviewCheckSummary, QaReviewSummary, VisualAttestation,
};
use crate::publish::{ReviewFindingEntry, ReviewFindingRegions};
use crate::status::GateCheckSnapshot;
use crate::vision::{FindingRoute, QaFinding, QaVerdict};

const MAX_GITHUB_PAGES: usize = 100;

/// Shared 1-field GitHub JSON DTO (`{ "sha": "..." }`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ShaResp {
    pub sha: String,
}

/// Shared 1-field GitHub JSON DTO (`{ "id": 123 }`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct IdResp {
    pub id: u64,
}

/// Shared GitHub PR head response (`{ "head": { "sha": "..." } }`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PullHeadResponse {
    pub head: ShaResp,
}

/// Shared GitHub repository metadata response (`{ "private": true, "default_branch": "..." }`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RepoMetaResponse {
    pub private: bool,
    pub default_branch: Option<String>,
}

/// Shared GitHub contents API entry.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ContentEntry {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub path: String,
    pub sha: String,
    pub size: Option<usize>,
}

/// Raw PR review item returned by `GET /repos/{repo}/pulls/{pr}/reviews`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GitHubReviewItem {
    pub id: u64,
    pub state: String,
    pub commit_id: Option<String>,
    pub body: Option<String>,
    performed_via_github_app: Option<IdResp>,
    user: Option<GitHubUserItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubUserItem {
    login: String,
    #[serde(rename = "type")]
    user_type: Option<String>,
}

/// Configured QA App ID and the slug verified for that App.
#[derive(Clone, Copy)]
pub struct QaReviewAuthorPin<'a> {
    pub app_id: u64,
    pub slug: Option<&'a str>,
}

impl GitHubReviewItem {
    pub(crate) fn author_app_id(&self, qa_app: QaReviewAuthorPin<'_>) -> Option<u64> {
        if let Some(app) = &self.performed_via_github_app {
            return Some(app.id);
        }
        let slug = qa_app.slug.filter(|slug| is_valid_app_slug(slug))?;
        let user = self.user.as_ref()?;
        let (login, suffix) = user.login.split_at_checked(slug.len())?;
        (user.user_type.as_deref() == Some("Bot")
            && login.eq_ignore_ascii_case(slug)
            && suffix.eq_ignore_ascii_case("[bot]"))
        .then_some(qa_app.app_id)
    }
}

#[derive(Deserialize)]
struct CheckRunsPage {
    check_runs: Vec<GitHubCheckRunItem>,
}

#[derive(Deserialize)]
struct GitHubCheckRunItem {
    id: u64,
    name: String,
    head_sha: String,
    external_id: Option<String>,
    status: String,
    conclusion: Option<String>,
    app: Option<IdResp>,
    output: Option<CheckRunOutputRef>,
}

#[derive(Deserialize)]
struct CheckRunOutputRef {
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AttestationObligationWire {
    Object { review_id: String },
    Id(String),
}

impl AttestationObligationWire {
    fn into_review_id(self) -> String {
        match self {
            Self::Object { review_id } => review_id,
            Self::Id(id) => id,
        }
    }
}

#[derive(Deserialize)]
struct AttestationOverrideWire {
    #[serde(default)]
    policy_digest: Option<String>,
}

#[derive(Deserialize)]
struct AttestationPayloadWire {
    head_sha: String,
    base_sha: String,
    classification: QaClassification,
    policy_digest: String,
    #[serde(default)]
    obligations: Vec<AttestationObligationWire>,
    #[serde(rename = "override", default)]
    override_entry: Option<AttestationOverrideWire>,
    #[serde(default)]
    delegation: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct GateReasonsPayloadWire {
    reasons: Vec<String>,
}

/// Validates a commit SHA for the named input field.
pub(crate) fn validate_sha_field(field: &'static str, sha: &str) -> QaResult<String> {
    validate_commit_sha(sha).map_err(|err| QaError::InvalidInput {
        field,
        detail: err.to_string(),
    })
}

/// Validates `(repo, pr, head_sha)` for PR-scoped QA operations.
pub(crate) fn validate_pr_head(
    repo: &str,
    pr: u64,
    head_sha: &str,
) -> QaResult<(RepoSlug, String)> {
    if pr == 0 {
        return Err(QaError::InvalidInput {
            field: "pr",
            detail: "PR number must be positive".to_owned(),
        });
    }
    let repo_slug = RepoSlug::parse(repo).map_err(|err| QaError::InvalidInput {
        field: "repo",
        detail: err.to_string(),
    })?;
    let head = validate_sha_field("head_sha", head_sha)?;
    Ok((repo_slug, head))
}

/// Maps a [`QaVerdict`] to the SQLite [`QaRunVerdict`] representation.
pub const fn map_verdict_to_store(verdict: QaVerdict) -> QaRunVerdict {
    match verdict {
        QaVerdict::Passed => QaRunVerdict::Passed,
        QaVerdict::Failed => QaRunVerdict::Failed,
        QaVerdict::Blocked => QaRunVerdict::Blocked,
        QaVerdict::Inconclusive => QaRunVerdict::Inconclusive,
    }
}

/// Converts blocking [`QaFinding`] entries into consolidated [`ReviewFindingEntry`] records.
pub fn blocking_findings_to_review_entries<'a>(
    findings: impl IntoIterator<Item = &'a QaFinding>,
) -> Vec<ReviewFindingEntry> {
    findings
        .into_iter()
        .filter(|f| f.route == FindingRoute::Blocking)
        .map(|f| ReviewFindingEntry {
            id: f.id.clone(),
            severity: f.severity,
            body: format!("{} — {}", f.actual, f.correction),
            regions: ReviewFindingRegions {
                reference: f.reference_region,
                actual: f.actual_region,
            },
        })
        .collect()
}

/// Snapshot of authentic GitHub check runs read for a PR head under the 3-App trust boundary.
#[derive(Debug, Clone, Default)]
pub struct GateChecksSnapshot {
    pub attestation: Option<VisualAttestation>,
    pub attestation_check_id: Option<u64>,
    pub pair_review_check: Option<PairReviewCheckSummary>,
    pub gate_check: Option<GateCheckSnapshot>,
    pub gate_check_id: Option<u64>,
    pub latest_automatic_gate_runs: Vec<AutomaticGateRun>,
}

#[derive(Debug, Clone)]
pub struct AutomaticGateRun {
    pub pr: u64,
    pub id: u64,
}

pub struct GateChecksRequest<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub identities: AppIdentities,
}

/// Fetches the check runs attributed to each configured App for the specified PR head.
pub async fn fetch_gate_checks_with(
    github: &GitHubClient,
    qa_token: &SecretString,
    req: GateChecksRequest<'_>,
) -> QaResult<GateChecksSnapshot> {
    let GateChecksRequest {
        repo,
        pr,
        head_sha,
        identities,
    } = req;
    let (repo_slug, head) = validate_pr_head(repo, pr, head_sha)?;
    let (all_runs, truncated) = github
        .get_paginated_envelope::<CheckRunsPage, GitHubCheckRunItem, _>(
            qa_token,
            PaginatedGetRequest {
                base_path: &format!("/repos/{repo_slug}/commits/{head}/check-runs?filter=all"),
                per_page: 100,
                max_pages: MAX_GITHUB_PAGES,
                options: RequestOptions::with_priority(Priority::Normal),
            },
            |page| page.check_runs,
        )
        .await?;
    if truncated {
        return Err(QaError::EvidenceVerification(format!(
            "check-runs pagination exceeded {MAX_GITHUB_PAGES} pages"
        )));
    }

    Ok(project_gate_checks(&all_runs, pr, &head, identities))
}

fn project_gate_checks(
    all_runs: &[GitHubCheckRunItem],
    pr: u64,
    head: &str,
    ids: AppIdentities,
) -> GateChecksSnapshot {
    let att_ext = format!("foreman-visual-attest:v1:{pr}:{head}");
    let gate_ext = format!("pair-qa-gate:v1:{pr}:{head}");
    let latest = |name: &str, app_id: u64, want_ext: Option<&str>| {
        all_runs
            .iter()
            .filter(|run| {
                run.name == name
                    && run.app.as_ref().is_some_and(|a| a.id == app_id)
                    && want_ext.is_none_or(|ext| {
                        run.external_id
                            .as_deref()
                            .is_some_and(|got| got.eq_ignore_ascii_case(ext))
                    })
            })
            .max_by_key(|run| run.id)
    };

    let (attestation, attestation_check_id) = match latest(
        "Visual QA classification",
        ids.foreman_app_id,
        Some(&att_ext),
    ) {
        Some(run) => {
            let parsed = run
                .output
                .as_ref()
                .and_then(|o| o.text.as_deref())
                .and_then(|text| parse_attestation_text(text, ids.foreman_app_id, &att_ext))
                .filter(|att| {
                    att.classification != QaClassification::NonUi
                        || (run.head_sha.eq_ignore_ascii_case(head)
                            && run.status == "completed"
                            && run.conclusion.as_deref() == Some("success"))
                });
            (parsed, Some(run.id))
        }
        None => (None, None),
    };

    let pair_review_check =
        latest("Pair review", ids.reviewer_app_id, None).map(|run| PairReviewCheckSummary {
            head_sha: run.head_sha.clone(),
            status: run.status.clone(),
            conclusion: run.conclusion.clone(),
            author_app_id: ids.reviewer_app_id,
        });

    let gate_run = latest("Visual QA", ids.qa_app_id, Some(&gate_ext));
    let gate_check = gate_run.map(|run| {
        let conclusion = match (run.status.as_str(), run.conclusion.as_deref()) {
            ("completed", Some("success")) => GateConclusion::Success,
            ("completed", Some("action_required")) => GateConclusion::ActionRequired,
            ("completed", _) => GateConclusion::Failure,
            _ => GateConclusion::InProgress,
        };
        let reasons = run
            .output
            .as_ref()
            .and_then(|o| o.text.as_deref())
            .and_then(parse_gate_reasons)
            .unwrap_or_default();
        GateCheckSnapshot {
            head_sha: run.head_sha.clone(),
            conclusion,
            reasons,
            author_app_id: ids.qa_app_id,
        }
    });

    GateChecksSnapshot {
        attestation,
        attestation_check_id,
        pair_review_check,
        gate_check,
        gate_check_id: gate_run.map(|run| run.id),
        latest_automatic_gate_runs: latest_automatic_gate_runs(all_runs, head, ids.qa_app_id),
    }
}

fn latest_automatic_gate_runs(
    runs: &[GitHubCheckRunItem],
    head: &str,
    qa_app_id: u64,
) -> Vec<AutomaticGateRun> {
    let mut latest = BTreeMap::new();
    for run in runs {
        if let Some(pr) = gate_run_pr(run, head, qa_app_id) {
            let current = latest.entry(pr).or_insert(run);
            if run.id > current.id {
                *current = run;
            }
        }
    }
    latest
        .into_iter()
        .filter_map(|(pr, run)| {
            (run.status == "completed"
                && run.conclusion.as_deref() == Some("success")
                && run
                    .output
                    .as_ref()
                    .and_then(|output| output.text.as_deref())
                    .and_then(parse_gate_reasons)
                    .is_some_and(|reasons| {
                        reasons == ["non_ui_classification"]
                            || reasons == ["delegated_acceptance_only"]
                    }))
            .then_some(AutomaticGateRun { pr, id: run.id })
        })
        .collect()
}

fn gate_run_pr(run: &GitHubCheckRunItem, head: &str, qa_app_id: u64) -> Option<u64> {
    if run.name != "Visual QA"
        || !run.head_sha.eq_ignore_ascii_case(head)
        || run.app.as_ref().is_none_or(|app| app.id != qa_app_id)
    {
        return None;
    }
    let (number, bound_head) = run
        .external_id
        .as_deref()?
        .strip_prefix("pair-qa-gate:v1:")?
        .split_once(':')?;
    number
        .parse::<u64>()
        .ok()
        .filter(|&pr| pr > 0 && bound_head.eq_ignore_ascii_case(head))
}

/// Parses the `<!-- foreman-visual-attest:v1 -->` JSON block from a check-run output.
pub fn parse_attestation_text(
    text: &str,
    author_app_id: u64,
    external_id: &str,
) -> Option<VisualAttestation> {
    let lines: Vec<&str> = text.lines().collect();
    let idx = lines
        .iter()
        .position(|line| *line == "<!-- foreman-visual-attest:v1 -->")?;
    let wire: AttestationPayloadWire = serde_json::from_str(lines.get(idx + 1)?).ok()?;
    Some(VisualAttestation {
        head_sha: wire.head_sha,
        base_sha: wire.base_sha,
        classification: wire.classification,
        policy_digest: wire.policy_digest,
        obligations: wire
            .obligations
            .into_iter()
            .map(AttestationObligationWire::into_review_id)
            .collect(),
        override_policy_digest: wire.override_entry.and_then(|o| o.policy_digest),
        delegated: wire.delegation.is_some(),
        author_app_id,
        external_id: external_id.to_owned(),
    })
}

/// Parses the `<!-- pair-qa-gate:v1 -->` JSON reasons array from a gate check-run output.
pub fn parse_gate_reasons(text: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let idx = lines
        .iter()
        .position(|line| *line == "<!-- pair-qa-gate:v1 -->")?;
    let wire: GateReasonsPayloadWire = serde_json::from_str(lines.get(idx + 1)?).ok()?;
    Some(wire.reasons)
}

/// Fetches all raw PR reviews across paginated GitHub REST pages using the caller's QA App token.
pub(crate) async fn list_pr_reviews_paginated_raw(
    github: &GitHubClient,
    qa_token: &SecretString,
    repo: &str,
    pr: u64,
) -> QaResult<Vec<GitHubReviewItem>> {
    if pr == 0 {
        return Err(QaError::InvalidInput {
            field: "pr",
            detail: "PR number must be positive".to_owned(),
        });
    }
    let repo_slug = RepoSlug::parse(repo).map_err(|err| QaError::InvalidInput {
        field: "repo",
        detail: err.to_string(),
    })?;
    let (items, truncated) = github
        .get_paginated::<GitHubReviewItem>(
            qa_token,
            PaginatedGetRequest {
                base_path: &format!("/repos/{repo_slug}/pulls/{pr}/reviews"),
                per_page: 100,
                max_pages: MAX_GITHUB_PAGES,
                options: RequestOptions::with_priority(Priority::Normal),
            },
        )
        .await?;
    if truncated {
        return Err(QaError::EvidenceVerification(format!(
            "PR reviews pagination exceeded {MAX_GITHUB_PAGES} pages"
        )));
    }
    Ok(items)
}

/// Fetches all App-authored PR reviews for `(repo, pr)` using the caller's QA App token.
/// The QA App pin identifies QA bot reviews that omit App metadata.
pub async fn list_pr_reviews_paginated(
    github: &GitHubClient,
    qa_token: &SecretString,
    repo: &str,
    pr: u64,
    qa_app: QaReviewAuthorPin<'_>,
) -> QaResult<Vec<QaReviewSummary>> {
    let raw = list_pr_reviews_paginated_raw(github, qa_token, repo, pr).await?;
    Ok(raw
        .into_iter()
        .filter_map(|r| {
            let author_app_id = r.author_app_id(qa_app)?;
            Some(QaReviewSummary {
                id: r.id,
                commit_id: r.commit_id?,
                state: r.state,
                body: r.body.unwrap_or_default(),
                author_app_id,
            })
        })
        .collect())
}
