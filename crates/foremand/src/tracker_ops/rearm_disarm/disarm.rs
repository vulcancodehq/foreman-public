use std::collections::HashMap;

use foreman_protocol::{
    DisarmAction, DisarmEntry, DisarmParams, DisarmResult, EXIT_FINDINGS, EXIT_OK,
    EXIT_USAGE_OR_ERROR,
};
use foreman_store::{IssueRecord, LaneRecord, PullRecord};

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::tracker_body::branch_issue;
use crate::tracker_ops::{
    has_label, invalid, is_open, load_repo, norm_repo, require_pos, write_tx::lock_pull_for_write,
};

use super::{AutoMerge, change_auto_merge, refresh_pull};

pub async fn handle_disarm(
    core: &DaemonCore,
    params: DisarmParams,
) -> ForemandResult<DisarmResult> {
    let repo = norm_repo(&params.repo)?;
    if let Some(p) = params.pr {
        require_pos(p, "--pr")?;
    }
    if let Some(b) = params.late_conflict {
        require_pos(b, "--late-conflict")?;
        if params.pr.is_none() {
            return Err(invalid("--late-conflict requires --pr"));
        }
    }
    load_repo(core, &repo).await?;
    if let (Some(pr), Some(blocker)) = (params.pr, params.late_conflict) {
        let entry = disarm_late_conflict(core, &repo, pr, blocker, params.dry_run).await?;
        let exit_code = if entry.action == DisarmAction::Refused {
            EXIT_FINDINGS
        } else {
            EXIT_OK
        };
        return Ok(DisarmResult {
            repo,
            results: vec![entry],
            exit_code,
        });
    }
    disarm_approval_gates(core, repo, &params).await
}

async fn disarm_late_conflict(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    blocker: u64,
    dry_run: bool,
) -> ForemandResult<DisarmEntry> {
    let active = core.store.list_active_lanes(Some(repo)).await?;
    let entry = |issue, action, reason: &str| DisarmEntry {
        dry_run,
        pr,
        issue,
        blocker: Some(blocker),
        action,
        reason: reason.into(),
        planned_op: None,
    };
    let (_guard, pull) = lock_pull_for_write(core, repo, pr, dry_run).await?;
    let Some((mut pull, read_at)) = pull.filter(|(p, _)| is_open(&p.state)) else {
        return Ok(entry(
            None,
            DisarmAction::Refused,
            "PR is not open or not found",
        ));
    };
    let issue = match late_conflict_issue(&pull, blocker, &active) {
        Ok(issue) => Some(issue),
        Err((issue, reason)) => return Ok(entry(issue, DisarmAction::Refused, reason)),
    };
    if !pull.auto_merge {
        return Ok(entry(
            issue,
            DisarmAction::Skipped,
            "auto-merge is already disarmed",
        ));
    }

    let mut result = entry(
        issue,
        DisarmAction::Disarmed,
        "late conflict between running lanes",
    );
    if dry_run {
        result.planned_op = Some(disable_op(&pull));
    } else {
        let change = AutoMerge::Disable {
            late_conflict: Some(blocker),
        };
        change_auto_merge(core, &mut pull, read_at, change).await??;
    }
    Ok(result)
}

fn late_conflict_issue(
    pull: &PullRecord,
    blocker: u64,
    active: &[LaneRecord],
) -> Result<u64, (Option<u64>, &'static str)> {
    let matches = |number| {
        if pull.closing_issues.is_empty() {
            branch_issue(&pull.branch) == Some(number)
        } else {
            pull.closing_issues.contains(&number)
        }
    };
    let mut matched = active.iter().filter(|l| matches(l.issue));
    let lane = matched
        .next()
        .filter(|_| matched.next().is_none())
        .ok_or((None, "PR must resolve to exactly one lane issue"))?;
    let issue = Some(lane.issue);
    if !lane.state.is_live() {
        return Err((issue, "PR lane is not running"));
    }
    if blocker == lane.issue {
        return Err((issue, "blocker equals PR lane issue"));
    }
    let blocker = active
        .iter()
        .find(|l| l.issue == blocker && l.state.is_live())
        .ok_or((issue, "blocker lane is not running"))?;
    if lane.started_at <= blocker.started_at {
        return Err((issue, "PR lane is not later-launched than blocker"));
    }
    Ok(lane.issue)
}

async fn disarm_approval_gates(
    core: &DaemonCore,
    repo: String,
    params: &DisarmParams,
) -> ForemandResult<DisarmResult> {
    let issues = core.store.list_issues(&repo, None).await?;
    let by_num: HashMap<_, _> = issues.iter().map(|i| (i.number, i)).collect();
    let pulls = core.store.list_pulls(&repo, Some("open")).await?;
    let mut results = Vec::new();
    let mut had_runtime_error = false;
    for pull in pulls
        .into_iter()
        .filter(|p| params.pr.is_none_or(|w| p.number == w))
    {
        let (entry, failed) = disarm_approval_gate(core, pull, &by_num, params.dry_run).await?;
        had_runtime_error |= failed;
        results.push(entry);
    }
    if let Some(pr) = params.pr
        && results.is_empty()
    {
        results.push(DisarmEntry {
            dry_run: params.dry_run,
            pr,
            issue: None,
            blocker: None,
            action: DisarmAction::Skipped,
            reason: "PR is not open or not found".into(),
            planned_op: None,
        });
    }
    let exit_code = if had_runtime_error {
        EXIT_USAGE_OR_ERROR
    } else if params.dry_run && results.iter().any(|e| e.action == DisarmAction::Disarmed) {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    };
    Ok(DisarmResult {
        repo,
        results,
        exit_code,
    })
}

async fn disarm_approval_gate(
    core: &DaemonCore,
    mut pull: PullRecord,
    issues: &HashMap<u64, &IssueRecord>,
    dry_run: bool,
) -> ForemandResult<(DisarmEntry, bool)> {
    let pr = pull.number;
    let entry = |issue, action, reason: String| DisarmEntry {
        dry_run,
        pr,
        issue,
        blocker: None,
        action,
        reason,
        planned_op: None,
    };
    let lock = core.pr_lock(&pull.repo, pr);
    let _guard = lock.lock().await;
    if let Some(stored) = core.store.get_pull(&pull.repo, pr).await? {
        pull = stored;
    }
    let read_at = match refresh_pull(core, &mut pull, dry_run).await? {
        Ok(read_at) => read_at,
        Err(err) => return Ok((entry(None, DisarmAction::Refused, err.to_string()), true)),
    };
    if !is_open(&pull.state) {
        return Ok((
            entry(
                None,
                DisarmAction::Skipped,
                format!("PR #{pr} is {}", pull.state),
            ),
            false,
        ));
    }
    let gated = pull
        .closing_issues
        .iter()
        .copied()
        .filter(|number| {
            issues
                .get(number)
                .is_some_and(|i| has_label(&i.labels, "needs: approval"))
        })
        .min();
    if gated.is_none() {
        return Ok((
            entry(
                None,
                DisarmAction::Skipped,
                "no approval-gated closing issue".into(),
            ),
            false,
        ));
    }
    if !pull.auto_merge {
        return Ok((
            entry(
                gated,
                DisarmAction::Skipped,
                "auto-merge is already disarmed".into(),
            ),
            false,
        ));
    }
    let mut result = entry(
        gated,
        DisarmAction::Disarmed,
        "approval-gated closing issue".into(),
    );
    if dry_run {
        result.planned_op = Some(disable_op(&pull));
    } else if let Err(err) = change_auto_merge(core, &mut pull, read_at, AutoMerge::DISABLE).await?
    {
        return Ok((entry(gated, DisarmAction::Refused, err.to_string()), true));
    }
    Ok((result, false))
}

fn disable_op(pull: &PullRecord) -> String {
    format!(
        "GRAPHQL disablePullRequestAutoMerge {}#{}",
        pull.repo, pull.number
    )
}
