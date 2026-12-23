mod auto_arm;
mod pulls;
mod verification;

use foreman_protocol::LaneResumeReason;
use foreman_store::sidecar::{OwedFollowUp, PullFollowUp};
use tracing::warn;

use crate::error::ForemandResult;

use super::SyncContext;

use self::auto_arm::ArmOutcome;
pub(super) use self::pulls::{ConflictOutcome, HeadObservation, PullUpdate};
pub use self::verification::is_required_check;
use self::verification::wake_still_applies;
pub(super) use self::verification::{CheckUpdate, PrHydrationUpdate, VerificationResult};

pub(super) struct TrackerStateEngine<'a> {
    ctx: &'a SyncContext,
}

impl SyncContext {
    /// Settles what stored pull request changes still require, for example after a restart. What
    /// fails stays owed until the next call.
    pub(crate) async fn settle_follow_ups(&self, repo: &str) {
        let owed = self.core.store.owed_follow_ups(repo).await;
        if let Some(owed) = self.or_recover_later(repo, "reading owed follow-ups", owed) {
            self.tracker().settle_all(repo, owed).await;
        }
    }
}

impl<'a> TrackerStateEngine<'a> {
    pub(super) fn new(ctx: &'a SyncContext) -> Self {
        Self { ctx }
    }

    /// Settles each follow-up and returns the woken lanes. What fails stays owed. The caller must
    /// not hold the PR lock.
    async fn settle_all(&self, repo: &str, owed: Vec<OwedFollowUp>) -> Vec<String> {
        let mut woken = Vec::new();
        for follow_up in owed {
            let pr = follow_up.pr;
            match Box::pin(self.settle(repo, &follow_up)).await {
                Ok(lanes) => woken.extend(lanes),
                Err(error) => {
                    warn!(repo, pr, %error, "pull request follow-up is still owed");
                    self.ctx.owe_recovery(repo);
                }
            }
        }
        woken
    }

    /// Wakes the lanes or arms the pull request, unless that is already settled or no longer
    /// applies, and returns the woken lanes.
    async fn settle(&self, repo: &str, follow_up: &OwedFollowUp) -> ForemandResult<Vec<String>> {
        let core = &self.ctx.core;
        let lock = core.follow_up_lock(repo, follow_up.pr);
        let _guard = lock.lock().await;
        let stored = core.store.owed_follow_ups(repo).await?;
        let Some(owed) = stored.into_iter().find(|owed| owed.is_same(follow_up)) else {
            return Ok(Vec::new());
        };
        let woken = match &owed.action {
            PullFollowUp::WakeLanes(reason) => self.wake_lanes(repo, &owed, *reason).await?,
            PullFollowUp::Arm { head_sha } => {
                match self
                    .auto_arm_and_park_for_pr(repo, owed.pr, head_sha)
                    .await?
                {
                    ArmOutcome::Parked => return Ok(Vec::new()),
                    ArmOutcome::NotNeeded => {}
                    ArmOutcome::Refused(error) => {
                        warn!(repo, pr = owed.pr, head_sha, %error, "GitHub refused post-approval arming");
                    }
                }
                Vec::new()
            }
        };
        let now = core.clock.now_unix();
        core.store.settle_follow_up(repo, owed, now).await?;
        Ok(woken)
    }

    async fn wake_lanes(
        &self,
        repo: &str,
        owed: &OwedFollowUp,
        reason: LaneResumeReason,
    ) -> ForemandResult<Vec<String>> {
        let store = &self.ctx.core.store;
        let (Some(record), Some(pull)) = (
            store.get_repo(repo).await?,
            store.get_pull(repo, owed.pr).await?,
        ) else {
            return Ok(Vec::new());
        };
        if !pull.state.eq_ignore_ascii_case("open") || !wake_still_applies(&pull, &record, reason) {
            return Ok(Vec::new());
        }
        self.ctx
            .lifecycle
            .wake_parked_lanes_for_pr(&pull, owed, reason)
            .await
    }
}
