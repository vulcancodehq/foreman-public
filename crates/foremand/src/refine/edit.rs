use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_body::body_revision;
use crate::tracker_ops::{foreman_block_json_for, verify_live_body};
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
    github
        .patch_issue(issue.number, json!({ "body": body }))
        .await?;
    if let Err(mismatch) = verify_live_body(github, issue.number, &body).await? {
        result.action = RefineAction::Failed;
        result.reasons.push(mismatch);
        return Ok(false);
    }
    issue.foreman_block_json = foreman_block_json_for(&body);
    issue.body = body;
    issue.updated_at = core.clock.now_unix();
    core.store.upsert_issue(issue.clone()).await?;
    Ok(true)
}

pub(super) async fn promote_labels(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    mut live_rec: IssueRecord,
    result: &mut RefineResult,
) -> ForemandResult<()> {
    match github
        .add_labels(live_rec.number, &["spec: ready".to_owned()])
        .await
    {
        Ok(()) => {
            if !has_spec_label(&live_rec.labels, "spec: ready") {
                live_rec.labels.push("spec: ready".to_owned());
            }
            live_rec.updated_at = core.clock.now_unix();
            core.store.upsert_issue(live_rec.clone()).await?;
        }
        Err(err) => {
            result.action = RefineAction::Partial;
            result
                .reasons
                .push(format!("spec-label-write-failed: {err}"));
            return Ok(());
        }
    }
    match github
        .remove_label(live_rec.number, "spec: draft", &live_rec.labels)
        .await
    {
        Ok(()) => {
            live_rec
                .labels
                .retain(|l| !l.eq_ignore_ascii_case("spec: draft"));
            live_rec.updated_at = core.clock.now_unix();
            core.store.upsert_issue(live_rec).await?;
        }
        Err(err) => {
            result.action = RefineAction::Partial;
            result
                .reasons
                .push(format!("spec-label-write-failed: {err}"));
            return Ok(());
        }
    }
    Ok(())
}
