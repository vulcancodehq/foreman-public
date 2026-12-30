use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{CreatedIssue, GitHubGateway, LivePull, NewIssue, store_created_issue};
use crate::tracker_ops::foreman_block_json_for;
use foreman_contract::body::normalize_lines;
use foreman_contract::config::{ForemanConfig, parse_config};
use foreman_protocol::{is_sha40, is_sha256_hex};
use foreman_store::{IssueRecord, parse_rfc3339_to_unix};
use std::collections::HashSet;

pub(super) struct PairReviewRecord {
    pub(super) approved: bool,
    pub(super) text: String,
}

pub(super) fn pr_target_matches(live: &LivePull, repo: &str, default_branch: &str) -> bool {
    live.base_ref_name.as_deref() == Some(default_branch)
        && live
            .base_repo
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(repo))
}

pub(super) async fn fetch_pair_review_for_head(
    github: &GitHubGateway<'_>,
    head_sha: &str,
) -> ForemandResult<PairReviewRecord> {
    let reviewer_app_id = github.reviewer_app_id()?;
    if head_sha.is_empty() {
        return Ok(PairReviewRecord {
            approved: false,
            text: String::new(),
        });
    }
    let latest = github
        .all_commit_check_runs(head_sha)
        .await?
        .into_iter()
        .filter(|run| {
            run.name.as_deref() == Some("Pair review")
                && run.head_sha.as_deref() == Some(head_sha)
                && run
                    .app
                    .as_ref()
                    .is_some_and(|identity| identity.id == Some(reviewer_app_id))
        })
        .max_by_key(|run| run.id);
    let Some(latest) = latest else {
        return Ok(PairReviewRecord {
            approved: false,
            text: String::new(),
        });
    };
    let approved = latest.status.as_deref() == Some("completed")
        && latest.conclusion.as_deref() == Some("success");
    let mut text = String::new();
    if let Some(summary) = latest.output.summary {
        text.push_str(&summary);
        text.push('\n');
    }
    if let Some(body) = latest.output.text {
        text.push_str(&body);
    }
    Ok(PairReviewRecord { approved, text })
}

pub(super) fn extract_reviewer_workload_digest(
    review_text: &str,
    root: u64,
    obligation_id: &str,
) -> Option<String> {
    let prefix = format!("Performance workload digest: #{root} {obligation_id} ");
    let mut digests: HashSet<String> = HashSet::new();
    for line in normalize_lines(review_text) {
        if let Some(rest) = line.strip_prefix(&prefix) {
            let candidate = rest.trim();
            if is_sha256_hex(candidate) {
                digests.insert(candidate.to_owned());
            }
        }
    }
    if digests.len() == 1 {
        digests.into_iter().next()
    } else {
        None
    }
}

pub(super) fn is_commit_sha(sha: &str) -> bool {
    is_sha40(sha) && sha.bytes().any(|b| b != b'0')
}

pub(super) fn merged_revision<'a>(
    pull: &'a foreman_store::PullRecord,
    live: Option<&'a LivePull>,
) -> Option<(&'a str, i64)> {
    if let Some(live) = live {
        let merge = live.merge_commit.as_deref().filter(|s| is_commit_sha(s))?;
        let merged_at = parse_rfc3339_to_unix(live.merged_at.as_deref()?)?;
        Some((merge, merged_at))
    } else {
        is_commit_sha(&pull.head_sha).then_some((pull.head_sha.as_str(), pull.updated_at))
    }
}

pub(super) fn parse_config_yaml(yaml: &str) -> ForemandResult<ForemanConfig> {
    parse_config(yaml).map_err(|e| ForemandError::InvalidConfig {
        reason: format!("invalid .github/foreman.yml: {e}"),
    })
}

pub(super) fn pull_scope_refusal(
    live: Option<&LivePull>,
    repo: &str,
    branch: &str,
) -> Option<&'static str> {
    let live = live?;
    if !pr_target_matches(live, repo, branch) {
        Some("pr-target-mismatch")
    } else {
        (!live.closing_issues_complete).then_some("closing-issues-truncated")
    }
}

pub(super) struct DraftIssue<'a> {
    pub(super) title: &'a str,
    pub(super) body: &'a str,
    pub(super) kind: &'a str,
}

pub(super) async fn file_draft_issue(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    source: &IssueRecord,
    draft: DraftIssue<'_>,
) -> ForemandResult<u64> {
    let mut labels: Vec<_> = source
        .labels
        .iter()
        .filter(|l| l.starts_with("area:") || l.starts_with("priority:"))
        .cloned()
        .collect();
    labels.push("spec: draft".to_owned());
    let milestone = match source.milestone.as_deref() {
        Some(title) => github.milestone_number(title).await?,
        None => None,
    };
    let CreatedIssue {
        number, updated_at, ..
    } = github
        .create_issue(NewIssue {
            title: draft.title,
            body: draft.body,
            labels: &labels,
            issue_type: Some(draft.kind),
            milestone,
        })
        .await?;
    store_created_issue(
        core,
        IssueRecord {
            repo: source.repo.clone(),
            number,
            state: "open".to_owned(),
            title: draft.title.to_owned(),
            body: draft.body.to_owned(),
            labels,
            milestone: source.milestone.clone().filter(|_| milestone.is_some()),
            issue_type: Some(draft.kind.to_owned()),
            foreman_block_json: foreman_block_json_for(draft.body),
            updated_at,
        },
    )
    .await?;
    Ok(number)
}
