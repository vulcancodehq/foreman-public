use foreman_protocol::{AuthorityAction, LaneState, RetireAction, RetireParams, RetireResult};
use foreman_store::{LaneRecord, LaneTransition, StoreError};
use std::sync::Arc;

use super::{authorize_basis, is_open, load_repo, norm_repo, require_pos};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::lifecycle::{LaneLifecycle, RetireLaneOutcome};
use crate::tracker_body::branch_issue;

pub async fn handle_retire(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    params: RetireParams,
) -> ForemandResult<RetireResult> {
    let repo = norm_repo(&params.repo)?;
    require_pos(params.issue, "issue number")?;
    let mut res = RetireResult {
        repo: repo.clone(),
        issue: params.issue,
        action: RetireAction::Refused,
        dry_run: params.dry_run,
        reasons: Vec::new(),
        authority: None,
        previous_state: None,
        attempts: None,
        stopped_active_lane: false,
    };
    match authorize_basis(
        core,
        &repo,
        params.basis,
        Some(AuthorityAction::RecoveryFollowup),
        Some(params.issue),
    )
    .await?
    {
        Ok(v) => res.authority = Some(v),
        Err((v, r)) => {
            res.authority = v;
            res.reasons = r;
            return Ok(res);
        }
    }
    let _ = load_repo(core, &repo).await?;
    let lanes = core.store.list_lanes_for_issue(&repo, params.issue).await?;
    let Some(lane) = lanes
        .iter()
        .max_by_key(|l| (!l.retired_without_process(), l.attempt_num))
    else {
        res.reasons.push("no lane record".to_owned());
        return Ok(res);
    };
    res.previous_state = Some(lane.state);
    res.attempts = lanes.iter().map(|l| l.attempt_num).max();
    if matches!(lane.state, LaneState::Retired | LaneState::Merged) {
        res.reasons
            .push(format!("lane is already terminal ({})", lane.state));
        return Ok(res);
    }
    if core
        .store
        .get_issue(&repo, params.issue)
        .await?
        .is_some_and(|i| !is_open(&i.state))
    {
        res.reasons
            .push("issue is closed; use foreman verify".to_owned());
        return Ok(res);
    }
    for pr in core.store.list_pulls(&repo, Some("open")).await? {
        if pr.closing_issues.contains(&params.issue)
            || branch_issue(&pr.branch) == Some(params.issue)
        {
            res.reasons.push(format!(
                "open PR #{} closes issue; use foreman pr-close first",
                pr.number
            ));
        }
    }
    if !res.reasons.is_empty() {
        return Ok(res);
    }

    res.stopped_active_lane = lane.state.is_live();
    if params.dry_run {
        res.action = RetireAction::Retired;
    } else if let Some(lifecycle) = lifecycle {
        retire_with_lifecycle(core, lifecycle, lane, &mut res).await?;
    } else {
        retire_without_lifecycle(core, lane, &mut res).await?;
    }
    Ok(res)
}

async fn retire_with_lifecycle(
    core: &DaemonCore,
    lifecycle: &LaneLifecycle,
    lane: &LaneRecord,
    res: &mut RetireResult,
) -> ForemandResult<()> {
    let now = core.clock.now_unix();
    match lifecycle.retire_lane(&lane.attempt_id, now).await? {
        RetireLaneOutcome::Retired {
            previous_state,
            stopped_active_lane,
        } => {
            res.previous_state = Some(previous_state);
            res.stopped_active_lane = stopped_active_lane;
            res.action = RetireAction::Retired;
        }
        RetireLaneOutcome::AlreadyTerminal(st) => {
            res.previous_state = Some(st);
            res.stopped_active_lane = false;
            res.reasons.push(format!("lane is already terminal ({st})"));
            res.action = RetireAction::Refused;
        }
    }
    Ok(())
}

async fn retire_without_lifecycle(
    core: &DaemonCore,
    lane: &LaneRecord,
    res: &mut RetireResult,
) -> ForemandResult<()> {
    let now = core.clock.now_unix();
    if lane.state.is_live() && lane.pid.is_some() {
        return Err(ForemandError::NotImplemented {
            op: "tracker.retire (active lane with live pid requires LaneLifecycle)".to_owned(),
        });
    }
    if let Some(cap) = lane
        .capability_id
        .as_deref()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
    {
        let _ = core.revoke_or_enqueue_capability(cap, None).await?;
    }
    let _ = core
        .governor
        .release_slots_for_holder(&lane.attempt_id)
        .await;
    match core
        .store
        .transition_lane(&lane.attempt_id, LaneTransition::Retired { ended_at: now })
        .await
    {
        Ok(_) => {
            res.action = RetireAction::Retired;
        }
        Err(StoreError::InvalidLaneTransition { from, .. })
            if matches!(from, LaneState::Merged | LaneState::Retired) =>
        {
            res.previous_state = Some(from);
            res.stopped_active_lane = false;
            res.reasons
                .push(format!("lane is already terminal ({from})"));
            res.action = RetireAction::Refused;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}
