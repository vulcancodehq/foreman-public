mod auto_arm;
mod pulls;
mod verification;

use foreman_protocol::WatchEvent;

use crate::error::ForemandResult;

use super::SyncContext;

pub(super) use self::pulls::{ConflictOutcome, HeadObservation, PullUpdate};
pub use self::verification::is_required_check;
pub(super) use self::verification::{CheckUpdate, PrHydrationUpdate, VerificationResult};

pub(super) struct TrackerStateEngine<'a> {
    ctx: &'a SyncContext,
}

impl<'a> TrackerStateEngine<'a> {
    pub(super) fn new(ctx: &'a SyncContext) -> Self {
        Self { ctx }
    }

    pub(super) async fn emit(&self, repo: &str, event: WatchEvent) -> ForemandResult<()> {
        if self.ctx.core.store.has_repo_watch_state(repo).await? {
            self.ctx.core.emit_event(event).await?;
        }
        Ok(())
    }
}
