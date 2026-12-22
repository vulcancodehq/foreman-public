use std::collections::BTreeMap;

use foreman_git::{RepoSlug, validate_commit_sha};
use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use foreman_store::Store;

use super::{RepoMetaResponse, validate_pr_head, verify_evidence_readback};
use crate::gate::{EvidenceVerification, QaReviewSummary, filter_live_qa_reviews};
use crate::publish::{PublishedEvidenceFile, parse_qa_review_body, validate_evidence_file_path};

pub struct PersistedEvidenceRequest<'a> {
    pub evidence_repo: &'a str,
    pub repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub qa_app_id: u64,
    pub explicit_evidence_commit: Option<&'a str>,
    pub reviews: &'a [QaReviewSummary],
}

/// Verifies stored evidence at the commit in the current head's QA receipt or explicit request.
pub async fn verify_persisted_evidence_readback_with(
    store: &Store,
    github: &GitHubClient,
    evidence_token: &SecretString,
    request: PersistedEvidenceRequest<'_>,
) -> EvidenceVerification {
    match verify_persisted_evidence_inner(store, github, evidence_token, request).await {
        Ok((commit, file_count)) => EvidenceVerification::Verified { commit, file_count },
        Err(reason) => EvidenceVerification::Unverified { reason },
    }
}

async fn verify_persisted_evidence_inner(
    store: &Store,
    github: &GitHubClient,
    evidence_token: &SecretString,
    request: PersistedEvidenceRequest<'_>,
) -> Result<(String, usize), String> {
    let PersistedEvidenceRequest {
        evidence_repo,
        repo,
        pr,
        head_sha,
        ..
    } = request;
    let (repo_slug, head) = validate_pr_head(repo, pr, head_sha).map_err(|e| e.to_string())?;
    let evidence_slug =
        RepoSlug::parse(evidence_repo).map_err(|e| format!("invalid evidence_repo: {e}"))?;
    let commit = evidence_commit(&request, repo_slug.as_str(), &head)?;

    let runs = store
        .list_qa_runs_for_pr_head(repo_slug.as_str(), pr, &head)
        .await
        .map_err(|e| format!("failed to query persisted QA runs: {e}"))?;
    let head_prefix = format!("{repo_slug}/pr-{pr}/{head}/");
    let mut expected: BTreeMap<String, PublishedEvidenceFile> = BTreeMap::new();
    for run in runs.into_iter().filter(|r| {
        r.evidence_commit
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&commit))
    }) {
        let Some(json_str) = run.evidence_files_json else {
            continue;
        };
        let files: Vec<PublishedEvidenceFile> = serde_json::from_str(&json_str)
            .map_err(|e| format!("corrupt evidence_files_json for {}: {e}", run.run_id))?;
        for f in files {
            validate_evidence_file_path(&f.path)
                .map_err(|_| format!("unsafe evidence path '{}'", f.path))?;
            if !f.path.starts_with(&head_prefix) {
                return Err(format!("evidence path '{}' escapes {head_prefix}", f.path));
            }
            if expected
                .get(&f.path)
                .is_some_and(|prev| prev.blob_sha != f.blob_sha || prev.size != f.size)
            {
                return Err(format!("conflicting evidence digest for '{}'", f.path));
            }
            expected.insert(f.path.clone(), f);
        }
    }
    if expected.is_empty() {
        return Err("no persisted evidence files found for commit".into());
    }

    let meta: RepoMetaResponse = github
        .get(
            evidence_token,
            &format!("/repos/{evidence_slug}"),
            RequestOptions::with_priority(Priority::Normal),
        )
        .await
        .map_err(|e| format!("evidence repo unreadable: {e}"))?;
    if !meta.private {
        return Err("evidence repository is not private".into());
    }

    let expected_vec: Vec<PublishedEvidenceFile> = expected.into_values().collect();
    verify_evidence_readback(
        github,
        evidence_token,
        evidence_slug.as_str(),
        &commit,
        &expected_vec,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok((commit, expected_vec.len()))
}

fn evidence_commit(
    request: &PersistedEvidenceRequest<'_>,
    repo: &str,
    head: &str,
) -> Result<String, String> {
    let live = filter_live_qa_reviews(request.reviews, request.qa_app_id, head)
        .into_iter()
        .filter_map(|r| parse_qa_review_body(&r.body, repo, request.pr, head, &r.state))
        .find_map(|x| x.evidence_commit);
    let raw_commit = match (request.explicit_evidence_commit, live) {
        (Some(a), Some(b)) if !a.eq_ignore_ascii_case(&b) => {
            return Err("evidence_commit disagrees with live QA review".into());
        }
        (Some(s), _) => s.to_owned(),
        (None, Some(s)) => s,
        (None, None) => return Err("no evidence commit found".into()),
    };
    validate_commit_sha(&raw_commit).map_err(|e| format!("invalid evidence commit: {e}"))
}
