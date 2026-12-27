use foreman_protocol::LaneState;
use foreman_store::PullRecord;
use tracing::debug;

use crate::error::ForemandResult;
use crate::tracker_body::branch_issue;

use super::LaneLifecycle;

pub(crate) fn linked_pull(pr: &PullRecord, issue: u64, recorded: Option<u64>) -> bool {
    pr.number > 0 && (recorded == Some(pr.number) || linked_issues(pr).any(|n| n == issue))
}

/// The open pull request that a lane without a recorded one worked on: the one its report names, or
/// else the only one that names its issue. Fails with the candidates if several remain.
pub(super) fn infer_pull(
    pulls: &[PullRecord],
    issue: u64,
    reported: Option<u64>,
) -> Result<Option<u64>, Vec<u64>> {
    let candidates: Vec<_> = pulls
        .iter()
        .filter(|pull| pull.state.eq_ignore_ascii_case("open") && linked_pull(pull, issue, None))
        .map(|pull| pull.number)
        .collect();
    match candidates[..] {
        [] => Ok(None),
        [only] => Ok(Some(only)),
        _ => match reported.filter(|number| candidates.contains(number)) {
            Some(number) => Ok(Some(number)),
            None => Err(candidates),
        },
    }
}

pub(super) fn linked_issues(pr: &PullRecord) -> impl Iterator<Item = u64> + '_ {
    pr.closing_issues
        .iter()
        .copied()
        .chain(std::iter::once_with(|| branch_issue(&pr.branch)).flatten())
}

impl LaneLifecycle {
    pub(crate) async fn bind_linked_pull(&self, pull: &PullRecord) -> ForemandResult<()> {
        if pull.number == 0
            || !pull.state.eq_ignore_ascii_case("open")
            || pull.head_sha.trim().is_empty()
        {
            return Ok(());
        }
        let mut issues = linked_issues(pull);
        let Some(issue) = issues.next() else {
            return Ok(());
        };
        if issues.any(|other| other != issue) {
            return Ok(());
        }
        let store = &self.core.store;
        if self.core.config.disable_auto_merge {
            let open = store.list_pulls(&pull.repo, Some("open")).await?;
            if infer_pull(&open, issue, None) != Ok(Some(pull.number)) {
                return Ok(());
            }
        }
        let lanes = store.list_lanes_for_issue(&pull.repo, issue).await?;
        let Some(lane) = lanes
            .iter()
            .max_by_key(|lane| (!lane.retired_without_process(), lane.attempt_num))
            .filter(|lane| {
                (lane.state.is_live() || lane.state == LaneState::Exited)
                    && lane.pr_number.is_none()
                    && lane.started_at <= pull.updated_at
            })
        else {
            return Ok(());
        };
        let corroborated = match self
            .core
            .review_corroborates_attempt(&pull.repo, pull.number, &pull.head_sha, &lane.attempt_id)
            .await
        {
            Ok(yes) => yes,
            Err(error) => {
                debug!(
                    repo = %pull.repo,
                    pr = pull.number,
                    attempt_id = %lane.attempt_id,
                    %error,
                    "skipping PR binding because local reviewer provenance could not be verified"
                );
                return Ok(());
            }
        };
        if !corroborated {
            return Ok(());
        }
        let lock = self.attempt_locks.get(lane.attempt_id.clone());
        let _guard = lock.lock().await;
        let still_matches = store
            .get_pull(&pull.repo, pull.number)
            .await?
            .is_some_and(|current| {
                current.state.eq_ignore_ascii_case("open")
                    && current.head_sha.eq_ignore_ascii_case(&pull.head_sha)
                    && linked_issues(&current).any(|n| n == issue)
            });
        if !still_matches {
            return Ok(());
        }
        store
            .bind_lane_pr(&lane.attempt_id, pull.number, &pull.head_sha)
            .await?;
        Ok(())
    }
}
