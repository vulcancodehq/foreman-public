use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, LiveIssue, body_conflict, github_step};
use crate::tracker_body::body_revision;
use crate::tracker_ops::{LabelWrite, verify_live_body_checked, write_label_checked};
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

pub(super) fn check_live_record_exclusion(
    core: &DaemonCore,
    record: &IssueRecord,
    live_meta: Option<&LiveIssue>,
    goal: Option<&foreman_contract::goal::GoalInput>,
) -> Option<String> {
    if !core.effective_exclude_labels(&record.repo, goal).is_empty()
        && live_meta.is_some_and(|meta| !meta.labels_complete)
    {
        return Some(format!(
            "#{} labels are incomplete on GitHub; cannot verify default_exclude_labels",
            record.number
        ));
    }
    core.excluded_issue_reason(&record.repo, record.number, &record.labels, goal)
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

pub(super) async fn publish_body_checked(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &mut IssueRecord,
    body: String,
    result: &mut RefineResult,
) -> ForemandResult<Option<bool>> {
    let written = github
        .patch_issue(issue.number, json!({ "body": body }))
        .await?;
    match verify_live_body_checked(core, github, written, &body).await? {
        Ok((stored, labels_complete)) => {
            *issue = stored;
            Ok(Some(labels_complete))
        }
        Err(mismatch) => {
            result.action = RefineAction::Failed;
            result.reasons.push(mismatch);
            Ok(None)
        }
    }
}

pub(super) async fn publish_body(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &mut IssueRecord,
    body: String,
    result: &mut RefineResult,
) -> ForemandResult<bool> {
    Ok(publish_body_checked(core, github, issue, body, result)
        .await?
        .is_some())
}

pub(super) async fn promote_labels(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    mut issue: IssueRecord,
    (goal, labels_complete): (Option<&foreman_contract::goal::GoalInput>, bool),
    result: &mut RefineResult,
) -> ForemandResult<()> {
    let judged_body = issue.body.clone();
    if !core.effective_exclude_labels(&issue.repo, goal).is_empty() && !labels_complete {
        result.action = RefineAction::Partial;
        result.reasons.push(format!(
            "spec-label-write-aborted: #{} labels are incomplete on GitHub; cannot verify default_exclude_labels",
            issue.number
        ));
        return Ok(());
    }
    if let Some(excluded) =
        core.excluded_issue_reason(&issue.repo, issue.number, &issue.labels, goal)
    {
        result.action = RefineAction::Partial;
        result
            .reasons
            .push(format!("spec-label-write-aborted: {excluded}"));
        return Ok(());
    }
    for (label, wanted) in [("spec: ready", true), ("spec: draft", false)] {
        let added = [label.to_owned()];
        let write = if wanted {
            LabelWrite::Add(&added)
        } else {
            LabelWrite::Remove(label)
        };
        let written = write_label_checked(core, github, &issue, write).await;
        let failure = match github_step(written)? {
            Ok((current, labels_complete)) => {
                issue = current;
                body_conflict(&issue, &judged_body)
                    .or_else(|| {
                        (!core.effective_exclude_labels(&issue.repo, goal).is_empty()
                            && !labels_complete)
                            .then(|| {
                                format!(
                                    "#{} labels are incomplete on GitHub; cannot verify default_exclude_labels",
                                    issue.number
                                )
                            })
                    })
                    .or_else(|| {
                        core.excluded_issue_reason(&issue.repo, issue.number, &issue.labels, goal)
                    })
                    .or_else(|| {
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
