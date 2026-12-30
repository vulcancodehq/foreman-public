use foreman_protocol::{
    AuthorityAction, AuthorityBasis, DecisionAuthor, IssueWriteAction, IssueWriteOp,
    IssueWriteParams, PrCloseAction, PrCloseParams, PrCloseResult, PrReadyAction, PrReadyParams,
    PrReadyResult, TrackerAuthorityView,
};
use foreman_store::PullRecord;
use serde_json::Value;

use super::{
    authorize_basis, handle_issue_write, invalid, is_closed, is_merged, is_open, load_repo,
    norm_repo,
    rearm_disarm::{AutoMerge, change_auto_merge},
    require_pos,
    write_tx::{lock_pull_for_write, store_written_pull},
};
use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;
use crate::tracker_body::{branch_issue, format_authority_receipt};

pub async fn handle_pr_close(
    core: &DaemonCore,
    params: PrCloseParams,
) -> ForemandResult<PrCloseResult> {
    let repo = norm_repo(&params.repo)?;
    require_pos(params.pr, "pr number")?;
    let delegated = delegated_close(params.basis)?;
    let mut res = PrCloseResult {
        dry_run: params.dry_run,
        repo: repo.clone(),
        pr: params.pr,
        action: PrCloseAction::Refused,
        reasons: Vec::new(),
        authority: None,
        disarmed: false,
        decision_heading: None,
        planned_ops: Vec::new(),
    };
    let _ = load_repo(core, &repo).await?;
    let (_guard, pull) = lock_pull_for_write(core, &repo, params.pr, params.dry_run).await?;
    let Some((mut pull, read_at)) = pull else {
        res.reasons.push(format!("PR #{} not found", params.pr));
        return Ok(res);
    };
    let subject = pr_close_subject(core, &pull, delegated, &mut res).await?;
    if !res.reasons.is_empty() {
        return Ok(res);
    }
    if let Some(subject) = subject {
        if !record_pr_closure(core, subject, params.basis, &mut res).await? {
            return Ok(res);
        }
        if pull.auto_merge {
            res.planned_ops.push(format!(
                "GRAPHQL disablePullRequestAutoMerge {repo}#{}",
                pull.number
            ));
            if !params.dry_run
                && let Err(err) =
                    change_auto_merge(core, &mut pull, read_at, AutoMerge::DISABLE).await?
            {
                res.action = PrCloseAction::Failed;
                res.reasons.push(err.to_string());
                return Ok(res);
            }
            res.disarmed = true;
        }
    } else {
        res.authority = Some(TrackerAuthorityView::FounderInSession);
    }

    res.planned_ops.push(format!(
        "PATCH /repos/{repo}/pulls/{} state=closed",
        params.pr
    ));
    if params.dry_run {
        res.action = PrCloseAction::Closed;
        return Ok(res);
    }
    let written = match GitHubGateway::for_repo(core, &repo)?
        .close_pull(params.pr)
        .await
    {
        Ok(written) => written,
        Err(err) => {
            res.action = PrCloseAction::Failed;
            res.reasons.push(err.to_string());
            return Ok(res);
        }
    };
    pull.state = "closed".to_owned();
    store_written_pull(core, &mut pull, read_at, &written, None).await?;
    res.action = PrCloseAction::Closed;
    Ok(res)
}

fn delegated_close(basis: AuthorityBasis) -> ForemandResult<bool> {
    Ok(match basis {
        AuthorityBasis::Founder => false,
        AuthorityBasis::Action {
            action: AuthorityAction::PrClosure,
        } => true,
        AuthorityBasis::Action { action } => {
            return Err(invalid(format!(
                "pr-close requires --founder or --action pr-closure, got {}",
                action.as_str()
            )));
        }
    })
}

async fn pr_close_subject(
    core: &DaemonCore,
    pull: &PullRecord,
    delegated: bool,
    res: &mut PrCloseResult,
) -> ForemandResult<Option<u64>> {
    let number = pull.number;
    if is_merged(&pull.state) {
        res.reasons.push(format!("PR #{number} is merged"));
    }
    if is_closed(&pull.state) {
        res.reasons.push(format!("PR #{number} is already closed"));
    }
    if pull.auto_merge && !delegated {
        res.reasons
            .push(format!("PR #{number} has auto-merge armed"));
    }
    let branch = branch_issue(&pull.branch);
    for lane in core.store.list_active_lanes(Some(&res.repo)).await? {
        if lane.state.is_live()
            && (branch == Some(lane.issue) || pull.closing_issues.contains(&lane.issue))
        {
            res.reasons.push(format!(
                "PR #{number} is owned by running lane for #{}",
                lane.issue
            ));
        }
    }
    if !delegated {
        return Ok(None);
    }
    match pull.closing_issues.as_slice() {
        [subject] => {
            if let Some(branch) = branch
                && branch != *subject
            {
                res.reasons.push(format!(
                    "PR #{number} branch issue #{branch} differs from closing issue #{subject}; use --founder"
                ));
            }
            Ok(Some(*subject))
        }
        _ => {
            res.reasons.push(format!(
                "PR #{number} needs exactly one same-repository closing issue; use --founder"
            ));
            Ok(None)
        }
    }
}

async fn record_pr_closure(
    core: &DaemonCore,
    subject: u64,
    basis: AuthorityBasis,
    res: &mut PrCloseResult,
) -> ForemandResult<bool> {
    let authority = match authorize_basis(
        core,
        &res.repo,
        basis,
        Some(AuthorityAction::PrClosure),
        Some(subject),
    )
    .await?
    {
        Ok(view) => view,
        Err((view, reasons)) => {
            res.authority = view;
            res.reasons = reasons;
            return Ok(false);
        }
    };
    let receipt = match &authority {
        TrackerAuthorityView::Delegated { check } => format_authority_receipt(check),
        TrackerAuthorityView::FounderInSession => unreachable!(),
    };
    res.authority = Some(authority);
    let pr = res.pr;
    let recorded = handle_issue_write(
        core,
        IssueWriteParams {
            repo: res.repo.clone(),
            dry_run: res.dry_run,
            op: IssueWriteOp::AppendDecision {
                issue: subject,
                by: DecisionAuthor::Coordinator,
                summary: Some(format!("close PR #{pr} as superseded")),
                body: format!(
                    "Close PR #{pr} as superseded by the issue's recorded choices.\n{receipt}"
                ),
                expect_revision: None,
                add_label: None,
                remove_label: None,
            },
        },
    )
    .await?;
    res.decision_heading = recorded.heading;
    res.planned_ops.extend(recorded.planned_ops);
    if matches!(
        recorded.action,
        IssueWriteAction::Appended | IssueWriteAction::AlreadyRecorded
    ) {
        return Ok(true);
    }
    res.action = if recorded.action == IssueWriteAction::Refused {
        PrCloseAction::Refused
    } else {
        PrCloseAction::Failed
    };
    res.reasons = recorded.reasons;
    Ok(false)
}

fn pair_review_succeeded(checks_json: &str) -> bool {
    let Ok(items) = serde_json::from_str::<Vec<Value>>(checks_json) else {
        return false;
    };
    items
        .iter()
        .rev()
        .find(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("Pair review"))
        })
        .and_then(|e| {
            e.get("conclusion")
                .or_else(|| e.get("state"))
                .and_then(Value::as_str)
        })
        .is_some_and(|s| s.eq_ignore_ascii_case("success") || s.eq_ignore_ascii_case("passed"))
}

pub async fn handle_pr_ready(
    core: &DaemonCore,
    params: PrReadyParams,
) -> ForemandResult<PrReadyResult> {
    let repo = norm_repo(&params.repo)?;
    require_pos(params.pr, "pr number")?;
    let mut res = PrReadyResult {
        dry_run: params.dry_run,
        repo: repo.clone(),
        pr: params.pr,
        action: PrReadyAction::Refused,
        reasons: Vec::new(),
        planned_ops: Vec::new(),
    };
    let _ = load_repo(core, &repo).await?;
    let (_guard, pull) = lock_pull_for_write(core, &repo, params.pr, params.dry_run).await?;
    let Some((mut pull, read_at)) = pull else {
        res.reasons.push(format!("PR #{} not found", params.pr));
        return Ok(res);
    };
    if !is_open(&pull.state) {
        res.reasons.push(format!("PR #{} is not open", params.pr));
    }
    let issue = branch_issue(&pull.branch);
    let lanes = core.store.list_lanes_for_repo(&repo).await?;
    if !issue.is_some_and(|n| lanes.iter().any(|l| l.issue == n)) {
        res.reasons
            .push(format!("PR #{} head branch has no ledger lane", params.pr));
    }
    if !pull.closing_issues.is_empty()
        && let Some(iss) = issue
        && !pull.closing_issues.contains(&iss)
    {
        res.reasons.push(format!(
            "PR #{} closing issues do not include its lane issue",
            params.pr
        ));
    }
    if !res.reasons.is_empty() {
        return Ok(res);
    }
    if !pull.draft {
        res.action = PrReadyAction::Skipped;
        return Ok(res);
    }
    if !pair_review_succeeded(&pull.checks_json) {
        res.reasons.push(format!(
            "Pair review has not succeeded on PR #{} head",
            params.pr
        ));
        return Ok(res);
    }
    res.planned_ops.push(format!(
        "GRAPHQL markPullRequestReadyForReview {repo}#{}",
        params.pr
    ));
    if params.dry_run {
        res.action = PrReadyAction::Ready;
        return Ok(res);
    }
    let written = GitHubGateway::for_repo(core, &repo)?
        .mark_pull_ready(params.pr)
        .await?;
    pull.draft = false;
    store_written_pull(core, &mut pull, read_at, &written, None).await?;
    res.action = PrReadyAction::Ready;
    Ok(res)
}
