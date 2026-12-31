use foreman_contract::body::extract_rfc_paths;
use foreman_contract::schema::is_valid_calendar_date;
use foreman_contract::{
    ClosureItemCounts, ClosureReviewInput, ClosureSubIssue, ProductLinks, closure_review_reasons,
    epic_review_counts,
};
use foreman_protocol::observability::{ClosureReviewSummary, ClosureSourceKind};
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, IssueCloseMode, IssueRelationKind, IssueWriteAction,
    IssueWriteOp, IssueWriteResult, LaneState,
};
use foreman_store::{IssueRecord, IssueRelation};
use serde_json::json;
use uuid::Uuid;

use super::{
    authorize_basis, has_label, invalid, is_closed, is_merged, is_open, load_issue_for_write,
    load_pull_for_write, new_iw_result, require_pos, today_utc,
    write_tx::{IssueWriteTx, LabelWrite},
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{
    GitHubGateway, LiveIssue, LiveSubIssue, github_step, plan_remove_label_op, store_issue,
};
use crate::tracker_body::{branch_issue, recorded_decision_for_date, remaining_questions};

const DELEGATED_CLOSE_GATES: [&str; 4] = [
    "needs: human",
    "needs: approval",
    "foreman: hold",
    "foreman: paused",
];

pub(super) async fn handle_issue_close(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    issue: u64,
    mode: IssueCloseMode,
) -> ForemandResult<IssueWriteResult> {
    require_pos(issue, "issue number")?;
    let (rec, live) = load_issue_for_write(core, repo, issue, dry_run).await?;
    let mut res = new_iw_result(repo, dry_run, Some(issue));
    if let Some((basis, action)) = close_authority(&mode)? {
        match authorize_basis(core, repo, basis, Some(action), Some(issue)).await? {
            Ok(view) => res.authority = Some(view),
            Err((view, reasons)) => {
                res.authority = view;
                res.reasons = reasons;
                return Ok(res);
            }
        }
    }

    let (reasons, leaves) = validate_close(core, &rec, live.as_ref(), &mode, dry_run).await?;
    res.reasons = reasons;
    if !res.reasons.is_empty() {
        return Ok(res);
    }
    if is_closed(&rec.state) {
        res.action = IssueWriteAction::AlreadyClosed;
        return Ok(res);
    }

    let (state_reason, duplicate_of) = close_outcome(&mode);
    let operation = match duplicate_of {
        Some(d) => format!(
            "GRAPHQL closeIssue {repo}#{issue} stateReason=DUPLICATE duplicateIssueId={repo}#{d}"
        ),
        None => {
            format!("PATCH /repos/{repo}/issues/{issue} state=closed state_reason={state_reason}")
        }
    };
    res.planned_ops.push(operation);
    if !dry_run {
        let github = GitHubGateway::for_repo(core, repo)?;
        let result = if let Some(d) = duplicate_of {
            github.close_duplicate(issue, d).await
        } else {
            github
                .patch_issue(
                    issue,
                    json!({ "state": "closed", "state_reason": state_reason }),
                )
                .await
        };
        let stored = match result {
            Ok(closed) => store_issue(core, closed).await,
            Err(err) => Err(err),
        };
        let failure = match github_step(stored)? {
            Ok(current) if is_closed(&current.state) => None,
            Ok(_) => Some(format!("issue #{issue} was reopened while it was closed")),
            Err(err) => Some(err.to_string()),
        };
        if let Some(failure) = failure {
            res.action = IssueWriteAction::Failed;
            res.reasons.push(failure);
            return Ok(res);
        }
        record_epic_review(core, &rec, &mode, leaves).await;
    }
    res.action = IssueWriteAction::Closed;
    Ok(res)
}

async fn record_epic_review(
    core: &DaemonCore,
    rec: &IssueRecord,
    mode: &IssueCloseMode,
    leaves: u64,
) {
    if matches!(mode, IssueCloseMode::CompletedEpic)
        && let Some(counts) = epic_review_counts(&rec.body)
    {
        let has_rfc = !extract_rfc_paths(&rec.body).is_empty();
        let source = (ClosureSourceKind::Epic, leaves, has_rfc);
        record_closure_review(core, rec, source, counts).await;
    }
}

/// Records a review that GitHub already holds, so a store failure is only logged.
pub(super) async fn record_closure_review(
    core: &DaemonCore,
    rec: &IssueRecord,
    (source_kind, reviewed_leaves, has_rfc): (ClosureSourceKind, u64, bool),
    counts: ClosureItemCounts,
) {
    let review = ClosureReviewSummary {
        review_id: Uuid::new_v4().to_string(),
        repo: rec.repo.clone(),
        source_issue: rec.number,
        source_kind,
        reviewed_leaves,
        has_rfc,
        product_gaps: counts.product_gaps,
        production_items: counts.production_items,
        created_at_ms: core.clock.now_utc().timestamp_millis(),
    };
    if let Err(error) = core.store.record_closure_review(review).await {
        tracing::warn!(issue = rec.number, %error, "could not record a closure review");
    }
}

fn close_authority(
    mode: &IssueCloseMode,
) -> ForemandResult<Option<(AuthorityBasis, AuthorityAction)>> {
    let (decision, basis, action) = match mode {
        IssueCloseMode::MergedPr { merged_pr } => {
            require_pos(*merged_pr, "merged_pr")?;
            return Ok(None);
        }
        IssueCloseMode::CompletedEpic => return Ok(None),
        IssueCloseMode::NotPlanned { decision, basis } => {
            (decision, basis, AuthorityAction::IssueClosureNotPlanned)
        }
        IssueCloseMode::Duplicate {
            duplicate_of,
            decision,
            basis,
        } => {
            require_pos(*duplicate_of, "duplicate_of")?;
            (decision, basis, AuthorityAction::IssueClosure)
        }
    };
    if !is_valid_calendar_date(decision) {
        return Err(invalid("decision must be YYYY-MM-DD"));
    }
    Ok(Some((*basis, action)))
}

fn close_outcome(mode: &IssueCloseMode) -> (&'static str, Option<u64>) {
    match mode {
        IssueCloseMode::MergedPr { .. } | IssueCloseMode::CompletedEpic => ("completed", None),
        IssueCloseMode::NotPlanned { .. } => ("not_planned", None),
        IssueCloseMode::Duplicate { duplicate_of, .. } => ("duplicate", Some(*duplicate_of)),
    }
}

async fn validate_close(
    core: &DaemonCore,
    rec: &IssueRecord,
    live: Option<&LiveIssue>,
    mode: &IssueCloseMode,
    dry_run: bool,
) -> ForemandResult<(Vec<String>, u64)> {
    let mut reasons = Vec::new();
    let mut leaves = 0;
    let closed = is_closed(&rec.state);
    match mode {
        IssueCloseMode::MergedPr { merged_pr } => {
            reasons = merged_close_reasons(core, rec, *merged_pr, dry_run).await?;
        }
        IssueCloseMode::CompletedEpic => {
            let children = sub_issues(core, rec, live).await?;
            let links = match live {
                _ if closed => ProductLinks::Historical,
                Some(_) => ProductLinks::Live,
                None => ProductLinks::Cached,
            };
            leaves = children.len() as u64;
            reasons = epic_close_reasons(rec, &children, &today_utc(core), links);
        }
        IssueCloseMode::NotPlanned { .. } | IssueCloseMode::Duplicate { .. } if !closed => {
            let children = sub_issues(core, rec, live).await?;
            reasons = discretionary_close_reasons(core, rec, &children, mode, dry_run).await?;
        }
        _ => {}
    }
    if let Some(live) = live.filter(|_| closed) {
        let (expected, duplicate_of) = close_outcome(mode);
        if let Some(actual) = &live.state_reason
            && !actual.eq_ignore_ascii_case(expected)
        {
            reasons.push(format!(
                "issue is already closed as {actual}, expected {}",
                expected.to_ascii_uppercase()
            ));
        }
        if let (Some(actual), Some(expected)) = (live.duplicate_of, duplicate_of)
            && actual != expected
        {
            reasons.push(format!(
                "issue is already closed as duplicate of #{actual}, expected #{expected}"
            ));
        }
    }
    Ok((reasons, leaves))
}

async fn merged_close_reasons(
    core: &DaemonCore,
    rec: &IssueRecord,
    number: u64,
    dry_run: bool,
) -> ForemandResult<Vec<String>> {
    let mut reasons = Vec::new();
    if is_epic(rec) {
        reasons.push("issue is an Epic; use --close --completed-epic".to_owned());
    }
    let merged = format!("PR #{number} is not merged");
    if let Some(pull) = load_pull_for_write(core, &rec.repo, number, dry_run).await? {
        if !is_merged(&pull.state) {
            reasons.push(merged);
        }
        if !pull.closing_issues.contains(&rec.number)
            && branch_issue(&pull.branch) != Some(rec.number)
        {
            reasons.push(format!("PR #{number} does not match issue #{}", rec.number));
        }
    } else {
        reasons.push(merged);
    }
    Ok(reasons)
}

fn epic_close_reasons(
    rec: &IssueRecord,
    children: &[LiveSubIssue],
    today: &str,
    product_links: ProductLinks,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !is_epic(rec) {
        reasons.push("issue is not an Epic".to_owned());
    }
    if children.is_empty() {
        reasons.push("issue has no sub-issues".to_owned());
    }
    reasons.extend(open_children(children));
    reasons.extend(label_reasons(
        rec,
        &[
            "needs: human",
            "needs: decision",
            "foreman: hold",
            "foreman: paused",
        ],
    ));
    let summaries: Vec<_> = children
        .iter()
        .map(|child| ClosureSubIssue {
            number: child.number,
            body: &child.body,
            labels: &child.labels,
            state_reason: child.state_reason.as_deref(),
        })
        .collect();
    reasons.extend(closure_review_reasons(ClosureReviewInput {
        body: &rec.body,
        sub_issues: &summaries,
        today,
        product_links,
    }));
    reasons
}

async fn discretionary_close_reasons(
    core: &DaemonCore,
    rec: &IssueRecord,
    children: &[LiveSubIssue],
    mode: &IssueCloseMode,
    dry_run: bool,
) -> ForemandResult<Vec<String>> {
    let (decision, basis) = match mode {
        IssueCloseMode::NotPlanned { decision, basis }
        | IssueCloseMode::Duplicate {
            decision, basis, ..
        } => (decision, basis),
        _ => unreachable!(),
    };
    let mut reasons: Vec<_> = open_children(children).collect();
    if is_epic(rec) && !children.is_empty() && reasons.is_empty() {
        reasons.push("issue is an Epic; use --close --completed-epic".to_owned());
    }
    if !recorded_decision_for_date(&rec.body, decision) {
        reasons.push(format!("no recorded decision for {decision}"));
    }
    if !remaining_questions(&rec.body).is_empty() {
        reasons.push("issue has an open decision".to_owned());
    }
    reasons.extend(label_reasons(rec, &["needs: decision"]));
    if let IssueCloseMode::Duplicate { duplicate_of, .. } = mode {
        if *duplicate_of == rec.number {
            reasons.push("duplicate target is the issue itself".to_owned());
        } else {
            match load_issue_for_write(core, &rec.repo, *duplicate_of, dry_run).await {
                Err(ForemandError::NotFound { .. }) => {
                    reasons.push(format!("duplicate target #{duplicate_of} does not exist"))
                }
                Err(err) => return Err(err),
                Ok(_) => {}
            }
        }
    }
    reasons.extend(active_work_reasons(core, rec).await?);
    if *basis != AuthorityBasis::Founder {
        reasons.extend(label_reasons(rec, &DELEGATED_CLOSE_GATES));
    }
    Ok(reasons)
}

async fn active_work_reasons(core: &DaemonCore, rec: &IssueRecord) -> ForemandResult<Vec<String>> {
    let mut reasons = Vec::new();
    for pr in core.store.list_pulls(&rec.repo, None).await? {
        if pr.closing_issues.contains(&rec.number) || branch_issue(&pr.branch) == Some(rec.number) {
            if is_merged(&pr.state) {
                reasons.push(format!(
                    "PR #{} is merged; use --close --merged-pr {}",
                    pr.number, pr.number
                ));
            } else if is_open(&pr.state) {
                reasons.push(format!("PR #{} is open", pr.number));
            }
        }
    }
    if core
        .store
        .list_lanes_for_issue(&rec.repo, rec.number)
        .await?
        .iter()
        .any(|l| {
            matches!(
                l.state,
                LaneState::Starting | LaneState::Running | LaneState::Resuming
            )
        })
    {
        reasons.push("issue has a running lane".to_owned());
    }
    Ok(reasons)
}

fn open_children(children: &[LiveSubIssue]) -> impl Iterator<Item = String> + '_ {
    children
        .iter()
        .filter(|child| !is_closed(&child.state))
        .map(|child| format!("sub-issue #{} is open", child.number))
}

fn label_reasons<'a>(
    rec: &'a IssueRecord,
    labels: &'a [&str],
) -> impl Iterator<Item = String> + 'a {
    labels
        .iter()
        .filter(|label| has_label(&rec.labels, label))
        .map(|label| format!("issue carries {label}"))
}

fn is_epic(rec: &IssueRecord) -> bool {
    rec.issue_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("epic"))
}

async fn cached_children(
    core: &DaemonCore,
    rec: &IssueRecord,
) -> ForemandResult<Vec<IssueRelation>> {
    let mut relations = core
        .store
        .list_issue_relations(&rec.repo, Some(IssueRelationKind::SubIssue))
        .await?;
    relations.retain(|rel| rel.parent_or_blocked == rec.number);
    Ok(relations)
}

async fn sub_issues(
    core: &DaemonCore,
    rec: &IssueRecord,
    live: Option<&LiveIssue>,
) -> ForemandResult<Vec<LiveSubIssue>> {
    if let Some(live) = live {
        return Ok(live.sub_issues.clone());
    }
    let relations = cached_children(core, rec).await?;
    let all = core.store.list_issues(&rec.repo, None).await?;
    Ok(relations
        .iter()
        .filter_map(|rel| all.iter().find(|i| i.number == rel.child_or_blocker))
        .map(|i| LiveSubIssue {
            number: i.number,
            state: i.state.clone(),
            state_reason: None,
            body: i.body.clone(),
            labels: i.labels.clone(),
        })
        .collect())
}

pub(super) async fn handle_issue_reclassify(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    op: IssueWriteOp,
) -> ForemandResult<IssueWriteResult> {
    let IssueWriteOp::ReclassifyAgent {
        issue,
        decision,
        basis,
    } = op
    else {
        unreachable!()
    };
    require_pos(issue, "issue number")?;
    if !is_valid_calendar_date(&decision) {
        return Err(invalid("decision must be YYYY-MM-DD"));
    }
    let mut res = new_iw_result(repo, dry_run, Some(issue));
    match authorize_basis(
        core,
        repo,
        basis,
        Some(AuthorityAction::IssueReclassification),
        Some(issue),
    )
    .await?
    {
        Ok(v) => res.authority = Some(v),
        Err((view, reasons)) => {
            res.authority = view;
            res.reasons = reasons;
            return Ok(res);
        }
    }
    let (mut rec, live) = load_issue_for_write(core, repo, issue, dry_run).await?;
    if !is_open(&rec.state) {
        res.reasons.push("issue is closed".to_owned());
    }
    let has_subs = match live {
        Some(live) => !live.sub_issues.is_empty(),
        None => !cached_children(core, &rec).await?.is_empty(),
    };
    if is_epic(&rec) || has_subs {
        res.reasons
            .push("cannot reclassify an Epic or issue with sub-issues".to_owned());
    }
    if !recorded_decision_for_date(&rec.body, &decision) {
        res.reasons
            .push(format!("no recorded decision for {decision}"));
    }
    let Some(remove) = reclassification_labels(&rec, &mut res) else {
        return Ok(res);
    };
    for label in &remove {
        res.planned_ops
            .push(plan_remove_label_op(repo, issue, label)?);
    }
    res.planned_ops.push(format!(
        "POST /repos/{repo}/issues/{issue}/labels [\"spec: draft\"]"
    ));
    if !dry_run {
        let tx = IssueWriteTx::new(core, repo)?;
        let add = ["spec: draft".to_owned()];
        let writes: Vec<_> = remove
            .iter()
            .map(|label| {
                if label.eq_ignore_ascii_case("needs: human") {
                    LabelWrite::RemoveGate(label)
                } else {
                    LabelWrite::Remove(label)
                }
            })
            .chain([LabelWrite::Add(&add)])
            .collect();
        if let Err(reason) = tx.sync_labels(&mut rec, &writes).await? {
            res.action = IssueWriteAction::Failed;
            res.reasons.push(reason);
            return Ok(res);
        }
    }
    res.action = IssueWriteAction::Reclassified;
    Ok(res)
}

fn reclassification_labels(rec: &IssueRecord, res: &mut IssueWriteResult) -> Option<Vec<String>> {
    let human: Vec<_> = rec
        .labels
        .iter()
        .filter(|l| l.eq_ignore_ascii_case("needs: human"))
        .cloned()
        .collect();
    let specs: Vec<_> = rec
        .labels
        .iter()
        .filter(|l| l.to_ascii_lowercase().starts_with("spec:"))
        .cloned()
        .collect();
    if human.is_empty() && specs.iter().any(|label| label != "spec: draft") {
        res.reasons.push("issue is not a human item".to_owned());
    }
    if !res.reasons.is_empty() {
        return None;
    }
    if human.is_empty() && specs == ["spec: draft"] {
        res.action = IssueWriteAction::AlreadyAgent;
        return None;
    }
    Some(
        human
            .into_iter()
            .chain(specs.into_iter().filter(|l| l != "spec: draft"))
            .collect(),
    )
}
