use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, body_conflict, github_step};
use crate::tracker_body::body_revision;
use crate::tracker_ops::verify_live_body;
use foreman_protocol::{RefineAction, RefineChoiceChanges, RefineLabelChanges, RefineResult};
use foreman_store::IssueRecord;
use serde_json::json;

pub(super) fn empty_refine_result(issue: u64, base: String, dry_run: bool) -> RefineResult {
    RefineResult {
        dry_run,
        issue,
        action: RefineAction::Refused,
        reasons: Vec::new(),
        base,
        refreshed_at: None,
        revision_before: None,
        revision_after: None,
        cleared: Vec::new(),
        dropped: Vec::new(),
        labels: RefineLabelChanges::default(),
        changes: Vec::new(),
        choices: RefineChoiceChanges::default(),
        decisions: None,
        findings: Vec::new(),
        gaps: Vec::new(),
        warnings: Vec::new(),
        founder_notices: Vec::new(),
    }
}

pub(super) fn no_config() -> ForemandError {
    ForemandError::InvalidConfig {
        reason: "repository has no parsed .github/foreman.yml; run foreman lint".to_owned(),
    }
}

pub(super) fn has_spec_label(labels: &[String], name: &str) -> bool {
    labels.iter().any(|label| label.eq_ignore_ascii_case(name))
}

pub(super) fn check_live_revision(
    body: &str,
    expected: Option<&str>,
    result: &mut RefineResult,
) -> Option<String> {
    let live = body_revision(body);
    let reason = expected
        .filter(|rev| *rev != live)
        .map(|rev| format!("stale issue body: expected revision {rev}, live revision {live}"));
    result.revision_before = Some(live);
    reason
}

pub(super) fn record_gap_findings(result: &mut RefineResult) {
    result.findings = result
        .gaps
        .iter()
        .map(|gap| format!("{}: {}", gap.section.as_str(), gap.message))
        .collect();
}

pub(super) async fn publish_body(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &mut IssueRecord,
    body: String,
    result: &mut RefineResult,
) -> ForemandResult<bool> {
    let written = github
        .patch_issue(issue.number, json!({ "body": body }))
        .await?;
    match verify_live_body(core, github, written, &body).await? {
        Ok(stored) => {
            *issue = stored;
            Ok(true)
        }
        Err(mismatch) => {
            result.action = RefineAction::Failed;
            result.reasons.push(mismatch);
            Ok(false)
        }
    }
}

pub(super) async fn promote_labels(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    mut issue: IssueRecord,
    result: &mut RefineResult,
) -> ForemandResult<()> {
    let number = issue.number;
    let judged_body = issue.body.clone();
    for (label, wanted) in [("spec: ready", true), ("spec: draft", false)] {
        let written = if wanted {
            github.add_labels(number, &[label.to_owned()]).await
        } else {
            github.remove_label(number, label, &issue.labels).await
        };
        let refreshed = match written {
            Ok(()) => github.refresh_issue(core, number).await,
            Err(err) => Err(err),
        };
        let failure = match github_step(refreshed)? {
            Ok(current) => {
                issue = current;
                body_conflict(&issue, &judged_body).or_else(|| {
                    (has_spec_label(&issue.labels, label) != wanted)
                        .then(|| format!("GitHub does not show the change to {label:?}"))
                })
            }
            Err(err) => Some(err.to_string()),
        };
        if let Some(failure) = failure {
            result.action = RefineAction::Partial;
            result
                .reasons
                .push(format!("spec-label-write-failed: {failure}"));
            break;
        }
    }
    Ok(())
}
