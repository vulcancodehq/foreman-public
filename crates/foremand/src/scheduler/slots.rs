use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use foreman_git::RepoSlug;
use foreman_protocol::{SlotKind, SlotLeaseView, SlotStatusView};
use foreman_store::{
    BuildSlotAcquireRequest, SlotAcquireOutcome, SlotHeartbeatOutcome, SlotReleaseOutcome,
    parse_rfc3339_to_unix,
};
use tokio::sync::Notify;
use uuid::Uuid;

use super::ResourceGovernor;
use crate::error::{ForemandError, ForemandResult};

/// Maximum permitted `wait_timeout_ms` for `slot.acquire` requests (10 minutes).
pub const MAX_SLOT_WAIT_TIMEOUT_MS: u64 = 600_000;

/// Outcome of a single non-blocking build slot acquisition attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotAcquireStep {
    Acquired(SlotLeaseView),
    Busy { message: String, retry_at: i64 },
}

pub struct SlotLeaseRequest<'a> {
    pub kind: SlotKind,
    pub holder_id: &'a str,
    pub repo: Option<&'a str>,
    pub lease_ttl_secs: Option<u64>,
    pub max_per_holder: Option<u32>,
}

pub(crate) struct SlotWaiterGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for SlotWaiterGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

impl ResourceGovernor {
    pub fn slot_notify(&self) -> &Arc<Notify> {
        &self.slot_notify
    }

    pub fn waiting_slot_acquirers(&self) -> usize {
        self.slot_waiters.load(Ordering::Acquire)
    }

    pub(crate) fn register_slot_waiter(&self) -> SlotWaiterGuard {
        self.slot_waiters.fetch_add(1, Ordering::AcqRel);
        SlotWaiterGuard {
            counter: Arc::clone(&self.slot_waiters),
        }
    }

    /// Performs a single atomic attempt to claim a durable slot lease of `kind`.
    pub async fn try_acquire_slot_once(
        &self,
        request: SlotLeaseRequest<'_>,
    ) -> ForemandResult<SlotAcquireStep> {
        let SlotLeaseRequest {
            kind,
            holder_id,
            repo,
            lease_ttl_secs,
            max_per_holder,
        } = request;
        let holder = holder_id.trim();
        if holder.is_empty() {
            return Err(ForemandError::InvalidParams(
                "holder_id must not be empty".to_owned(),
            ));
        }
        let canonical_repo = repo
            .map(|raw| {
                Ok::<_, ForemandError>(RepoSlug::parse(raw)?.canonical().as_str().to_owned())
            })
            .transpose()?;
        let ttl_secs = self.config.effective_lease_ttl_secs(lease_ttl_secs);
        let now_unix = self.clock.now_unix();
        let lease_id = Uuid::new_v4().to_string();

        let outcome = self
            .store
            .acquire_build_slot_atomic(BuildSlotAcquireRequest {
                lease_id,
                kind,
                max_slots: self.config.max_builds,
                max_per_holder,
                holder_id: holder.to_owned(),
                repo: canonical_repo,
                now_unix,
                ttl_secs,
            })
            .await?;

        let (message, earliest_expires) = match outcome {
            SlotAcquireOutcome::Acquired(rec) => {
                return Ok(SlotAcquireStep::Acquired(rec.to_view()));
            }
            SlotAcquireOutcome::Full {
                earliest_expires_at,
            } => (
                format!(
                    "all {} {} slots are occupied",
                    self.config.max_builds,
                    kind.as_str()
                ),
                earliest_expires_at,
            ),
            SlotAcquireOutcome::RepoLimitReached {
                repo,
                max_builds,
                earliest_expires_at,
            } => (
                format!(
                    "repo {repo} reached max_builds quota ({max_builds}) for {} slots",
                    kind.as_str()
                ),
                earliest_expires_at,
            ),
            SlotAcquireOutcome::HolderLimitReached {
                holder_id,
                max_per_holder,
                earliest_expires_at,
            } => (
                format!(
                    "holder {holder_id} reached max_builds_per_lane ({max_per_holder}) for {} slots",
                    kind.as_str()
                ),
                earliest_expires_at,
            ),
        };

        let retry_at = earliest_expires
            .as_deref()
            .and_then(parse_rfc3339_to_unix)
            .unwrap_or_else(|| now_unix.saturating_add(1));

        Ok(SlotAcquireStep::Busy { message, retry_at })
    }

    /// Best-effort rollback of a newly acquired slot when the peer disconnects, shuts down, or
    /// fails post-acquire capability verification before receiving the reply.
    pub async fn rollback_acquired_slot(&self, lease_id: &str) {
        let _ = self
            .store
            .release_build_slot(lease_id, None, self.clock.now_unix())
            .await;
        self.slot_notify.notify_waiters();
    }

    /// Extends a durable slot lease. Fails closed on missing/expired lease or holder mismatch.
    pub async fn heartbeat_slot(
        &self,
        lease_id: &str,
        expected_holder_id: Option<&str>,
        lease_ttl_secs: Option<u64>,
    ) -> ForemandResult<SlotLeaseView> {
        let lease_id = lease_id.trim();
        if lease_id.is_empty() {
            return Err(ForemandError::InvalidParams(
                "lease_id must not be empty".to_owned(),
            ));
        }
        let ttl_secs = self.config.effective_lease_ttl_secs(lease_ttl_secs);
        let now_unix = self.clock.now_unix();
        match self
            .store
            .heartbeat_build_slot(lease_id, expected_holder_id, now_unix, ttl_secs)
            .await?
        {
            SlotHeartbeatOutcome::Updated(rec) => Ok(rec.to_view()),
            SlotHeartbeatOutcome::NotFound => Err(ForemandError::NotFound {
                entity: "slot_lease",
                key: lease_id.to_owned(),
            }),
            SlotHeartbeatOutcome::HolderMismatch { .. } => Err(ForemandError::Forbidden(format!(
                "slot lease {lease_id} is owned by another holder"
            ))),
        }
    }

    /// Releases a durable slot lease and immediately wakes waiting acquirers.
    pub async fn release_slot(
        &self,
        lease_id: &str,
        expected_holder_id: Option<&str>,
    ) -> ForemandResult<SlotLeaseView> {
        let lease_id = lease_id.trim();
        if lease_id.is_empty() {
            return Err(ForemandError::InvalidParams(
                "lease_id must not be empty".to_owned(),
            ));
        }
        match self
            .store
            .release_build_slot(lease_id, expected_holder_id, self.clock.now_unix())
            .await?
        {
            SlotReleaseOutcome::Released(rec) => {
                self.slot_notify.notify_waiters();
                Ok(rec.to_view())
            }
            SlotReleaseOutcome::NotFound => Err(ForemandError::NotFound {
                entity: "slot_lease",
                key: lease_id.to_owned(),
            }),
            SlotReleaseOutcome::HolderMismatch { .. } => Err(ForemandError::Forbidden(format!(
                "slot lease {lease_id} is owned by another holder"
            ))),
        }
    }

    /// Releases all build slot leases owned by `holder_id` (invoked on lane exit/stop/recovery)
    /// and immediately wakes waiting acquirers if any were released.
    pub async fn release_slots_for_holder(&self, holder_id: &str) -> ForemandResult<u64> {
        let deleted = self.store.release_build_slots_for_holder(holder_id).await?;
        if deleted > 0 {
            self.slot_notify.notify_waiters();
        }
        Ok(deleted)
    }

    /// Prunes expired build slot leases and notifies waiters if any slots became free.
    pub async fn prune_expired_slots(&self) -> ForemandResult<u64> {
        let deleted = self
            .store
            .prune_expired_build_slots(self.clock.now_unix())
            .await?;
        if deleted > 0 {
            self.slot_notify.notify_waiters();
        }
        Ok(deleted)
    }

    /// Returns current utilization and active leases for `kind`.
    pub async fn slot_status(&self, kind: SlotKind) -> ForemandResult<SlotStatusView> {
        let now_unix = self.clock.now_unix();
        let active = self
            .store
            .list_active_build_slots(Some(kind), now_unix)
            .await?;
        let active_count = active.len() as u32;
        let max_slots = self.config.max_builds;
        Ok(SlotStatusView {
            kind,
            max_slots,
            active_count,
            available_count: max_slots.saturating_sub(active_count),
            leases: active.iter().map(|r| r.to_view()).collect(),
        })
    }
}
