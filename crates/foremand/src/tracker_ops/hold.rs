use foreman_protocol::{
    HoldBodyStep, HoldLinkStep, HoldParams, HoldResult, HoldStatus, HoldSteps, IssueRelationKind,
};
use foreman_store::IssueRecord;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{PlannedHoldBody, plan_hold_body, validate_single_line};

use super::{
    invalid, is_open, load_issue_for_write, load_repo, norm_repo, record_relation, require_pos,
    today_utc,
    write_tx::{IssuePatch, IssueWriteTx},
};

pub async fn handle_hold(core: &DaemonCore, params: HoldParams) -> ForemandResult<HoldResult> {
    let repo = norm_repo(&params.repo)?;
    require_pos(params.issue, "issue")?;
    require_pos(params.until, "until")?;
    validate_single_line(&params.reason, "--reason").map_err(invalid)?;

    let mut report = HoldResult {
        dry_run: params.dry_run,
        repo,
        status: HoldStatus::Refused,
        issue: params.issue,
        until: params.until,
        reason: None,
        decision: None,
        heading: None,
        steps: HoldSteps {
            link: HoldLinkStep::Failed,
            body: HoldBodyStep::Failed,
        },
        reasons: Vec::new(),
    };
    if params.issue == params.until {
        report
            .reasons
            .push("an issue cannot hold on itself".to_owned());
        return Ok(report);
    }
    load_repo(core, &report.repo).await?;
    let (subject, live_subject) =
        match load_issue_for_write(core, &report.repo, params.issue, params.dry_run).await {
            Ok(pair) => pair,
            Err(ForemandError::NotFound { .. }) => {
                report
                    .reasons
                    .push("issue is not open in the snapshot".to_owned());
                return Ok(report);
            }
            Err(err) => return Err(err),
        };
    if !is_open(&subject.state) {
        report.reasons.push("issue is closed".to_owned());
        return Ok(report);
    }
    if !blocker_is_open(core, &report).await? {
        report
            .reasons
            .push("--until must name an open local issue".to_owned());
        return Ok(report);
    }
    let plan = match plan_hold_body(
        &subject.body,
        params.until,
        &params.reason,
        &today_utc(core),
    ) {
        Ok(plan) => plan,
        Err(reason) => {
            report.reasons.push(reason);
            return Ok(report);
        }
    };
    let linked = if let Some(live) = live_subject {
        live.blocked_by
            .iter()
            .any(|(r, n)| r.eq_ignore_ascii_case(&report.repo) && *n == params.until)
    } else {
        core.store
            .list_issue_relations(&report.repo, Some(IssueRelationKind::BlockedBy))
            .await?
            .iter()
            .any(|r| r.parent_or_blocked == params.issue && r.child_or_blocker == params.until)
    };

    apply_hold(core, subject, plan, linked, &mut report).await?;
    Ok(report)
}

async fn blocker_is_open(core: &DaemonCore, report: &HoldResult) -> ForemandResult<bool> {
    match load_issue_for_write(core, &report.repo, report.until, report.dry_run).await {
        Ok((blocker, _)) => Ok(is_open(&blocker.state)),
        Err(ForemandError::NotFound { .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

async fn apply_hold(
    core: &DaemonCore,
    mut issue: IssueRecord,
    plan: PlannedHoldBody,
    linked: bool,
    report: &mut HoldResult,
) -> ForemandResult<()> {
    report.decision = plan.decision;
    report.heading = plan.heading;
    report.reason = plan.reason;
    let complete = linked && plan.present;
    report.status = if complete {
        HoldStatus::AlreadyHeld
    } else {
        HoldStatus::Held
    };
    if report.dry_run || complete {
        report.steps = HoldSteps {
            link: if linked {
                HoldLinkStep::Present
            } else {
                HoldLinkStep::Added
            },
            body: if plan.present {
                HoldBodyStep::Present
            } else {
                HoldBodyStep::Written
            },
        };
        return Ok(());
    }

    let tx = IssueWriteTx::new(core, &report.repo)?;
    if plan.present {
        report.steps.body = HoldBodyStep::Present;
    }
    if linked {
        report.steps.link = HoldLinkStep::Present;
    } else {
        if let Err(err) = tx
            .github
            .blocked_by(issue.number, &report.repo, report.until, false)
            .await
        {
            report.status = HoldStatus::Failed;
            report.reasons.push(err.to_string());
            return Ok(());
        }
        record_relation(
            core,
            &report.repo,
            issue.number,
            report.until,
            IssueRelationKind::BlockedBy,
        )
        .await?;
        report.steps.link = HoldLinkStep::Added;
    }
    if !plan.present {
        match tx
            .patch_and_verify_body(&mut issue, IssuePatch::body(&plan.body))
            .await?
        {
            Ok(()) => report.steps.body = HoldBodyStep::Written,
            Err(reason) => {
                report.status = if linked {
                    HoldStatus::Failed
                } else {
                    HoldStatus::Partial
                };
                report.reasons.push(reason);
            }
        }
    }
    Ok(())
}
