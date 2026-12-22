use foreman_protocol::{
    AuthorityAction, AuthorityBasis, DecideBodyStep, DecideGateStep, DecideParams, DecideResult,
    DecideStatus, DecideSteps, IssueRelationKind, TrackerAuthorityView,
};
use foreman_store::IssueRecord;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{
    DecideAnswerInput, DetectedAmendment, PlannedBody, amendment_notices, body_revision,
    decide_marker, format_authority_receipt, is_incident_repair, is_question_id,
    parse_incident_markers, plan_decide_answer, remaining_questions,
};
use crate::tracker_ops::{
    authorize_basis, check_rev_format, has_label, invalid, is_open, load_issue_for_write,
    norm_repo, require_pos, today_utc,
    write_tx::{IssuePatch, IssueWriteTx, LabelWrite},
};

pub async fn handle_decide(
    core: &DaemonCore,
    params: DecideParams,
) -> ForemandResult<DecideResult> {
    let repo = norm_repo(&params.repo)?;
    let expect_rev = validate_request(&params)?;
    let (rec, _) = load_issue_for_write(core, &repo, params.issue, params.dry_run).await?;
    let revision = body_revision(&rec.body);
    let mut report = DecideResult {
        dry_run: params.dry_run,
        repo,
        issue: params.issue,
        status: DecideStatus::Refused,
        steps: DecideSteps {
            body: DecideBodyStep::Failed,
            gate: DecideGateStep::Kept,
        },
        decision: None,
        heading: None,
        revision_before: Some(revision.clone()),
        revision_after: Some(revision.clone()),
        remaining: remaining_questions(&rec.body),
        authority: None,
        founder_notice: None,
        reland: params.reland,
        reasons: Vec::new(),
    };
    if !is_open(&rec.state) {
        report.reasons.push("issue is closed".to_owned());
        return Ok(report);
    }
    let authority =
        match authorize_basis(core, &report.repo, params.basis, None, Some(params.issue)).await? {
            Ok(view) => view,
            Err((view, reasons)) => {
                report.authority = view;
                report.reasons = reasons;
                return Ok(report);
            }
        };
    let evidence = match &authority {
        TrackerAuthorityView::FounderInSession => "Authority: founder in session".to_owned(),
        TrackerAuthorityView::Delegated { check } => format_authority_receipt(check),
    };
    report.authority = Some(authority);

    let input = DecideAnswerInput {
        repo: &report.repo,
        params: &params,
    };
    let recorded = rec.body.contains(&decide_marker(input));
    if let Some(expected) = expect_rev
        && expected != revision
        && !recorded
    {
        return Err(ForemandError::Conflict(format!(
            "stale revision: expected {expected}, current {revision}"
        )));
    }
    if let Some(reland) = params.reland
        && !recorded
        && let Err(reason) = validate_relanding(core, &rec, reland, params.dry_run).await?
    {
        report.reasons.push(reason);
        return Ok(report);
    }

    match plan_decide_answer(&rec.body, input, &evidence, &today_utc(core)) {
        Ok((body, amendments)) => {
            apply_answer(
                core,
                rec,
                PlannedAnswer { body, amendments },
                &params,
                &mut report,
            )
            .await?;
        }
        Err(reason) => report.reasons.push(reason),
    }
    Ok(report)
}

fn validate_request(params: &DecideParams) -> ForemandResult<Option<&str>> {
    require_pos(params.issue, "issue number")?;
    if !is_question_id(&params.question) {
        return Err(invalid("question must match Q<n>"));
    }
    let expect_rev = check_rev_format(params.expect_revision.as_deref())?;
    if !params.dry_run && expect_rev.is_none() {
        return Err(invalid("--expect-revision is required for live decide"));
    }
    let is_revert = matches!(
        params.basis,
        AuthorityBasis::Action {
            action: AuthorityAction::MainRevert
        }
    );
    if is_revert != params.reland.is_some() {
        return Err(invalid(
            "--reland is required if and only if --action main-revert",
        ));
    }
    if let Some(reland) = params.reland {
        require_pos(reland, "--reland")?;
    }
    Ok(expect_rev)
}

async fn validate_relanding(
    core: &DaemonCore,
    incident: &IssueRecord,
    number: u64,
    dry_run: bool,
) -> ForemandResult<Result<(), String>> {
    if number == incident.number {
        return Ok(Err(
            "main-revert requires a distinct re-landing issue".to_owned()
        ));
    }
    if !is_incident_repair(incident.issue_type.as_deref(), &incident.labels)
        || parse_incident_markers(&incident.body).is_empty()
    {
        return Ok(Err(
            "main-revert requires an open incident repair with an incident marker".to_owned(),
        ));
    }
    let (reland, live) = match load_issue_for_write(core, &incident.repo, number, dry_run).await {
        Ok(pair) => pair,
        Err(ForemandError::NotFound { .. }) => {
            return Ok(Err("re-landing issue is not found".to_owned()));
        }
        Err(err) => return Err(err),
    };
    if !is_open(&reland.state)
        || is_incident_repair(reland.issue_type.as_deref(), &reland.labels)
        || !parse_incident_markers(&reland.body).is_empty()
    {
        return Ok(Err(
            "main-revert requires an open non-incident re-landing issue".to_owned(),
        ));
    }
    let blocked = if let Some(live) = live {
        live.blocked_by
            .iter()
            .any(|(repo, issue)| repo == &incident.repo && *issue == incident.number)
    } else {
        core.store
            .list_issue_relations(&incident.repo, Some(IssueRelationKind::BlockedBy))
            .await?
            .iter()
            .any(|rel| rel.parent_or_blocked == number && rel.child_or_blocker == incident.number)
    };
    Ok(blocked
        .then_some(())
        .ok_or_else(|| "re-landing issue must be blocked by the incident".to_owned()))
}

struct PlannedAnswer {
    body: PlannedBody,
    amendments: Vec<DetectedAmendment>,
}

async fn apply_answer(
    core: &DaemonCore,
    mut rec: IssueRecord,
    answer: PlannedAnswer,
    params: &DecideParams,
    report: &mut DecideResult,
) -> ForemandResult<()> {
    let PlannedBody {
        body,
        heading,
        decision,
        present,
    } = answer.body;
    report.decision = decision;
    report.heading = Some(heading);
    report.remaining = remaining_questions(&body);
    report.revision_after = Some(body_revision(&body));
    let status = if present {
        DecideStatus::AlreadyAnswered
    } else {
        DecideStatus::Answered
    };
    let body_step = if present {
        DecideBodyStep::Present
    } else {
        DecideBodyStep::Written
    };
    if params.dry_run {
        report.status = status;
        report.steps = DecideSteps {
            body: body_step,
            gate: decide_gate(&report.remaining, &rec),
        };
        return Ok(());
    }

    let tx = IssueWriteTx::new(core, &report.repo)?;
    if !present
        && let Err(reason) = tx
            .patch_and_verify_body(&mut rec, IssuePatch::body(&body))
            .await?
    {
        report.status = DecideStatus::Failed;
        report.reasons.push(reason);
        return Ok(());
    }
    report.steps.body = body_step;
    report.founder_notice = answer_notice(params, report, &answer.amendments);
    report.steps.gate = decide_gate(&report.remaining, &rec);
    if report.steps.gate == DecideGateStep::Removed
        && let Err(reason) = tx
            .sync_labels(&mut rec, &[LabelWrite::RemoveGate("needs: decision")])
            .await?
    {
        report.steps.gate = DecideGateStep::Failed;
        report.status = DecideStatus::Partial;
        report.reasons.push(reason);
        return Ok(());
    }
    report.status = status;
    Ok(())
}

fn decide_gate(remaining: &[String], rec: &IssueRecord) -> DecideGateStep {
    if !remaining.is_empty() {
        DecideGateStep::Kept
    } else if has_label(&rec.labels, "needs: decision") {
        DecideGateStep::Removed
    } else {
        DecideGateStep::Absent
    }
}

fn answer_notice(
    params: &DecideParams,
    report: &DecideResult,
    amends: &[DetectedAmendment],
) -> Option<foreman_protocol::TrackerFounderNotice> {
    let repo = &report.repo;
    let issue = report.issue;
    match params.basis {
        AuthorityBasis::Action {
            action: AuthorityAction::ScopeAmendment,
        } => amendment_notices(repo, issue, amends).into_iter().next(),
        AuthorityBasis::Action {
            action: AuthorityAction::ProductChoice,
        } => {
            let dec = report.decision.as_deref().unwrap_or("D?");
            Some(foreman_protocol::TrackerFounderNotice {
                key: format!("product-choice:{repo}#{issue}:{dec}"),
                message: format!(
                    "{repo}#{issue} {} {dec}: {}. A later change can reverse this choice.",
                    params.question, params.summary
                ),
            })
        }
        _ => None,
    }
}
