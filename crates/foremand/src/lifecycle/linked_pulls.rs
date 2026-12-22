use foreman_protocol::LaneState;
use foreman_store::PullRecord;

use crate::error::ForemandResult;
use crate::tracker_body::branch_issue;

use super::LaneLifecycle;

pub(super) fn linked_pull(pr: &PullRecord, issue: u64, recorded: Option<u64>) -> bool {
    pr.number > 0 && (recorded == Some(pr.number) || linked_issues(pr).any(|n| n == issue))
}

pub(super) fn linked_issues(pr: &PullRecord) -> impl Iterator<Item = u64> + '_ {
    pr.closing_issues
        .iter()
        .copied()
        .chain(std::iter::once_with(|| branch_issue(&pr.branch)).flatten())
}

impl LaneLifecycle {
    pub(crate) async fn bind_linked_pull(&self, pull: &PullRecord) -> ForemandResult<()> {
        let mut issues = linked_issues(pull);
        let Some(issue) = issues.next() else {
            return Ok(());
        };
        if pull.number == 0 || issues.any(|other| other != issue) {
            return Ok(());
        }
        let store = &self.core.store;
        let lanes = store.list_lanes_for_issue(&pull.repo, issue).await?;
        if let Some(lane) = lanes
            .iter()
            .max_by_key(|lane| (!lane.retired_without_process(), lane.attempt_num))
            .filter(|lane| {
                (lane.state.is_live() || lane.state == LaneState::Exited)
                    && lane.pr_number.is_none()
                    && lane.started_at <= pull.updated_at
            })
        {
            let lock = self.attempt_locks.get(lane.attempt_id.clone());
            let _guard = lock.lock().await;
            store.bind_lane_pr(&lane.attempt_id, pull.number).await?;
        }
        Ok(())
    }
}
