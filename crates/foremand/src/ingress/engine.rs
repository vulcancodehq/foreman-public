mod auto_arm;
mod decided_arms;
mod pulls;
mod verification;

use foreman_protocol::LaneResumeReason;
use foreman_store::sidecar::{OwedFollowUp, PullFollowUp};
use foreman_store::tracker::PullEffects;
use tracing::warn;

use crate::error::ForemandResult;

use super::SyncContext;
use super::visual_qa::open_pull;

use self::auto_arm::ArmOutcome;
pub(super) use self::decided_arms::{AllowedArm, DecidedArms, UnrecordedArms};
pub(super) use self::pulls::{
    ConflictOutcome, HeadObservation, PullTransition, PullUpdate, VisualQaInputs,
};
pub use self::verification::is_required_check;
pub(super) use self::verification::{
    CheckSnapshot, CheckUpdate, PrHydrationUpdate, VerificationResult,
};
pub(crate) use self::verification::{
    decode_required_checks, pull_verification_gates, required_checks, verification_blocks_parking,
    wake_still_applies,
};

pub(super) struct TrackerStateEngine<'a> {
    ctx: &'a SyncContext,
}

#[derive(Default)]
pub(super) struct SettledFollowUps {
    pub woken: Vec<String>,
    /// False also if another settlement had already taken the arm.
    pub attempted_arm: bool,
}

impl SyncContext {
    /// Settles what stored pull request changes still require, for example after a restart. What
    /// fails stays owed until the next call.
    pub(crate) async fn settle_follow_ups(&self, repo: &str) {
        let tracker = self.tracker();
        for arm in self.unrecorded_arms.of(repo) {
            tracker.record_allowed_arm(repo, &arm).await;
        }
        let owed = self.core.store.owed_follow_ups(repo).await;
        if let Some(owed) = self.or_recover_later(repo, "reading owed follow-ups", owed) {
            tracker.settle_all(repo, &owed).await;
        }
    }
}

impl<'a> TrackerStateEngine<'a> {
    pub(super) fn new(ctx: &'a SyncContext) -> Self {
        Self { ctx }
    }

    /// Returns the lowest ID that an arm decided after this call can have.
    pub(super) fn next_decided_arm(&self, repo: &str, pr: u64) -> u64 {
        self.ctx.decided_arms.next(repo, pr)
    }

    /// Arms the head that a Visual QA pass allowed. The arm is owed first, so that an attempt that
    /// fails before GitHub decides is repeated. The caller must not hold the PR or Visual QA lock.
    pub(super) async fn arm_allowed_head(&self, repo: &str, arm: AllowedArm) {
        self.ctx.unrecorded_arms.keep(repo, arm.clone());
        let owed = self.record_allowed_arm(repo, &arm).await;
        self.settle_all(repo, &owed).await;
    }

    /// Stores a kept arm as owed unless it lapsed. If that fails, it stays kept for a catch-up.
    async fn record_allowed_arm(&self, repo: &str, arm: &AllowedArm) -> Vec<OwedFollowUp> {
        let owed = self.owe_undecided_arm(repo, arm).await;
        if owed.is_ok() {
            self.ctx.unrecorded_arms.remove(repo, arm);
        }
        let step = "storing the arm that Visual QA allows";
        let owed = self.ctx.or_recover_later(repo, step, owed);
        owed.unwrap_or_default()
    }

    async fn owe_undecided_arm(
        &self,
        repo: &str,
        &AllowedArm {
            pr,
            ref head,
            since,
        }: &AllowedArm,
    ) -> ForemandResult<Vec<OwedFollowUp>> {
        let core = &self.ctx.core;
        let settling = core.follow_up_lock(repo, pr);
        let _settling = settling.lock().await;
        if self.ctx.decided_arms.decided_since(repo, pr, since) {
            return Ok(Vec::new());
        }
        let lock = core.pr_lock(repo, pr);
        let _guard = lock.lock().await;
        let Some(pull) = open_pull(self.ctx, repo, pr, head).await? else {
            return Ok(Vec::new());
        };
        let effects = PullEffects {
            follow_ups: vec![PullFollowUp::Arm {
                head_sha: pull.head_sha.clone(),
            }],
            ..PullEffects::default()
        };
        core.commit_pull(pull, effects).await
    }

    /// Settles each follow-up. What fails stays owed. The caller must not hold the PR lock.
    pub(super) async fn settle_all(&self, repo: &str, owed: &[OwedFollowUp]) -> SettledFollowUps {
        let mut settled = SettledFollowUps::default();
        for follow_up in owed {
            let pr = follow_up.pr;
            match Box::pin(self.settle(repo, follow_up)).await {
                Ok(None) => continue,
                Ok(Some(lanes)) => settled.woken.extend(lanes),
                Err(error) => {
                    warn!(repo, pr, %error, "pull request follow-up is still owed");
                    self.ctx.owe_recovery(repo);
                }
            }
            settled.attempted_arm |= matches!(follow_up.action, PullFollowUp::Arm { .. });
        }
        settled
    }

    /// Wakes the lanes or arms the pull request, unless that no longer applies, and returns the
    /// woken lanes, or `None` if the follow-up was already settled.
    async fn settle(
        &self,
        repo: &str,
        follow_up: &OwedFollowUp,
    ) -> ForemandResult<Option<Vec<String>>> {
        let core = &self.ctx.core;
        let lock = core.follow_up_lock(repo, follow_up.pr);
        let _guard = lock.lock().await;
        let stored = core.store.owed_follow_ups(repo).await?;
        let Some(owed) = stored.into_iter().find(|owed| owed.is_same(follow_up)) else {
            return Ok(None);
        };
        let woken = match &owed.action {
            PullFollowUp::WakeLanes(reason) => {
                Box::pin(self.wake_lanes(repo, &owed, *reason)).await?
            }
            PullFollowUp::Arm { head_sha } => {
                if self.arm_once(repo, &owed, head_sha).await? {
                    return Ok(Some(Vec::new()));
                }
                Vec::new()
            }
        };
        let now = core.clock.now_unix();
        core.store.settle_follow_up(repo, owed, now).await?;
        Ok(Some(woken))
    }

    /// Attempts the arm unless it was already decided, and returns whether parking settled it.
    async fn arm_once(
        &self,
        repo: &str,
        owed: &OwedFollowUp,
        head_sha: &str,
    ) -> ForemandResult<bool> {
        let (arms, pr) = (&self.ctx.decided_arms, owed.pr);
        if self.ctx.core.config.disable_auto_merge || arms.decided_since(repo, pr, owed.id()) {
            return Ok(false);
        }
        let outcome = self.auto_arm_and_park_for_pr(repo, pr, head_sha).await?;
        if !matches!(outcome, ArmOutcome::NotNeeded) {
            arms.record(repo, owed);
        }
        if let ArmOutcome::Refused(error) = &outcome {
            warn!(repo, pr, head_sha, %error, "GitHub refused post-approval arming");
        }
        Ok(matches!(outcome, ArmOutcome::Parked))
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
        let reviewer = self.ctx.core.reviewer_app_id();
        if !pull.state.eq_ignore_ascii_case("open")
            || !wake_still_applies(&pull, &record, reason, reviewer)
        {
            return Ok(Vec::new());
        }
        self.ctx
            .lifecycle
            .wake_parked_lanes_for_pr(&pull, owed, reason)
            .await
    }
}
