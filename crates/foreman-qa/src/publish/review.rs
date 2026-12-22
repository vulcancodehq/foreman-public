use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use serde::{Deserialize, Serialize};

use super::receipt::{
    ReviewBody, ReviewEvent, ReviewFindingEntry, ReviewRoundReceipt, format_qa_review_body,
};
use crate::error::{QaError, QaResult};
use crate::github_evidence::{
    PullHeadResponse, QaReviewAuthorPin, list_pr_reviews_paginated_raw, validate_pr_head,
};
use crate::vision::{QaVerdict, fold_verdicts};

/// Request parameters for [`publish_pr_review`].
#[derive(Debug, Clone)]
pub struct PublishReviewRequest {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub qa_app_id: u64,
    pub qa_app_slug: Option<String>,
    pub rounds: Vec<ReviewRoundReceipt>,
    pub findings: Vec<ReviewFindingEntry>,
    pub evidence_commit: Option<String>,
}

/// Result of publishing a consolidated PR review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedReview {
    pub review_id_gh: u64,
    pub html_url: Option<String>,
    pub verdict: QaVerdict,
    pub event: ReviewEvent,
    pub superseded_reviews: usize,
}

#[derive(Serialize)]
struct DismissReviewBody<'a> {
    message: &'a str,
}

#[derive(Serialize)]
struct UpdateReviewBody<'a> {
    body: &'a str,
}

#[derive(Serialize)]
struct CreateReviewBody {
    commit_id: String,
    event: &'static str,
    body: String,
}

#[derive(Deserialize)]
struct CreatedReviewResponse {
    id: u64,
    html_url: Option<String>,
}

/// Publishes one consolidated PR review for all rounds on `(repo, pr, head_sha)`:
/// validates all inputs before any GitHub API call, verifies PR head freshness before and after
/// posting, supersedes both dismissible (`APPROVED`/`CHANGES_REQUESTED`) and non-dismissible
/// (`COMMENTED`) prior QA reviews authored by `qa_app_id` on the same head (never touching human
/// or Pair code reviews), and posts a body with checksummed receipts.
pub async fn publish_pr_review(
    client: &GitHubClient,
    token: &SecretString,
    req: &PublishReviewRequest,
) -> QaResult<PublishedReview> {
    if req.qa_app_id == 0 {
        return Err(QaError::InvalidInput {
            field: "qa_app_id",
            detail: "qa_app_id must be positive".to_owned(),
        });
    }
    let (repo_slug, head_sha) = validate_pr_head(&req.repo, req.pr, &req.head_sha)?;
    let verdicts: Vec<QaVerdict> = req.rounds.iter().map(|r| r.verdict).collect();
    let verdict = fold_verdicts(&verdicts);
    let event = ReviewEvent::from_verdict(verdict);
    let body = format_qa_review_body(ReviewBody {
        repo: repo_slug.as_str(),
        pr: req.pr,
        head_sha: &head_sha,
        verdict,
        rounds: &req.rounds,
        findings: &req.findings,
        evidence_commit: req.evidence_commit.as_deref(),
    })?;

    let opts = RequestOptions::with_priority(Priority::Normal);
    let pr_path = format!("/repos/{}/pulls/{}", repo_slug.as_str(), req.pr);
    let pr_meta: PullHeadResponse = client.get(token, &pr_path, opts.clone()).await?;
    if !pr_meta.head.sha.eq_ignore_ascii_case(&head_sha) {
        return Err(QaError::StaleHead {
            expected: head_sha,
            observed: pr_meta.head.sha,
        });
    }

    let superseded_reviews =
        supersede_reviews(client, token, repo_slug.as_str(), &head_sha, req).await?;

    let created: CreatedReviewResponse = client
        .post(
            token,
            &format!("/repos/{}/pulls/{}/reviews", repo_slug.as_str(), req.pr),
            &CreateReviewBody {
                commit_id: head_sha.clone(),
                event: event.as_str(),
                body,
            },
            opts.clone(),
        )
        .await?;

    let post_pr: PullHeadResponse = client.get(token, &pr_path, opts).await?;
    if !post_pr.head.sha.eq_ignore_ascii_case(&head_sha) {
        return Err(QaError::StaleHead {
            expected: head_sha,
            observed: post_pr.head.sha,
        });
    }

    Ok(PublishedReview {
        review_id_gh: created.id,
        html_url: created.html_url,
        verdict,
        event,
        superseded_reviews,
    })
}

async fn supersede_reviews(
    client: &GitHubClient,
    token: &SecretString,
    repo: &str,
    head_sha: &str,
    req: &PublishReviewRequest,
) -> QaResult<usize> {
    let opts = RequestOptions::with_priority(Priority::Normal);
    let existing = list_pr_reviews_paginated_raw(client, token, repo, req.pr).await?;
    let qa_app = QaReviewAuthorPin {
        app_id: req.qa_app_id,
        slug: req.qa_app_slug.as_deref(),
    };

    let mut superseded_reviews = 0usize;
    for review in &existing {
        let same_app = review.author_app_id(qa_app) == Some(qa_app.app_id);
        let same_head = review
            .commit_id
            .as_deref()
            .is_some_and(|sha| sha.eq_ignore_ascii_case(head_sha));
        let is_qa_marker = review
            .body
            .as_deref()
            .is_some_and(|b| b.to_ascii_lowercase().contains("<!-- pair-qa-review:v1 "));
        if !(same_app && same_head && is_qa_marker) {
            continue;
        }

        match review.state.as_str() {
            "APPROVED" | "CHANGES_REQUESTED" => {
                let _: serde_json::Value = client
                    .put(
                        token,
                        &format!(
                            "/repos/{}/pulls/{}/reviews/{}/dismissals",
                            repo, req.pr, review.id
                        ),
                        &DismissReviewBody {
                            message: "Superseded by newer Visual QA review on same head",
                        },
                        opts.clone(),
                    )
                    .await?;
                superseded_reviews += 1;
            }
            "COMMENTED" => {
                let _: serde_json::Value = client
                    .put(
                        token,
                        &format!("/repos/{}/pulls/{}/reviews/{}", repo, req.pr, review.id),
                        &UpdateReviewBody {
                            body: "Superseded by newer Visual QA review on same head",
                        },
                        opts.clone(),
                    )
                    .await?;
                superseded_reviews += 1;
            }
            _ => {}
        }
    }

    Ok(superseded_reviews)
}
