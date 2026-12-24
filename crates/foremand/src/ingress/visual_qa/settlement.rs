use foreman_store::RepoRecord;
use foreman_store::sidecar::{OwedFollowUp, PullFollowUp};
use tokio::sync::OnceCell;

use super::{GATE_CHECK, PullPass, run_pull_pass};
use crate::ingress::SyncContext;
use crate::ingress::engine::{AllowedArm, SettledFollowUps, required_checks};

/// The follow-ups that one observation of a pull request owes, settled at most once.
pub(super) struct Settlement<'a> {
    ctx: &'a SyncContext,
    repo: &'a str,
    owed: &'a [OwedFollowUp],
    settled: OnceCell<SettledFollowUps>,
}

impl Settlement<'_> {
    /// Returns once the follow-ups are settled, whoever asked first. Arming stores the closing
    /// issues that it reads from GitHub, so a pass that depends on them awaits this before it reads
    /// the stored pull request.
    pub(super) async fn settle(&self) -> &SettledFollowUps {
        let settle = async || self.ctx.tracker().settle_all(self.repo, self.owed).await;
        self.settled.get_or_init(settle).await
    }
}

/// Settles `owed`, runs the Visual QA pass that became due with it, and returns the woken lanes.
/// An owed arm waits for the pass only if merging requires the gate that the pass publishes.
pub(in crate::ingress) async fn settle_with_visual_qa(
    ctx: &SyncContext,
    repo: &RepoRecord,
    pass: PullPass<'_>,
    owed: &[OwedFollowUp],
) -> Vec<String> {
    let name = &repo.repo;
    let settlement = Settlement {
        ctx,
        repo: name,
        owed,
        settled: OnceCell::new(),
    };
    let (tracker, pr) = (ctx.tracker(), pass.pr);
    let arm = owed
        .iter()
        .find(|follow_up| matches!(follow_up.action, PullFollowUp::Arm { .. }));
    let since = arm.map_or_else(|| tracker.next_decided_arm(name, pr), OwedFollowUp::id);
    let arm_needs_gate = arm.is_some()
        && required_checks(repo)
            .iter()
            .any(|check| check == GATE_CHECK);
    let run = run_pull_pass(ctx, repo, pass, Some(&settlement));
    let (allowed_arm, settled) = if arm_needs_gate {
        (run.await, settlement.settle().await)
    } else {
        tokio::join!(run, settlement.settle())
    };
    if let Some(head) = allowed_arm
        && !settled.attempted_arm
    {
        let arm = AllowedArm { pr, head, since };
        tracker.arm_allowed_head(name, arm).await;
    }
    settled.woken.clone()
}
