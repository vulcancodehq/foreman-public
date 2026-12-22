use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use foreman_protocol::{GovernorStatusView, HostPressureView, RouteExhaustionView, SlotKind};
use foreman_runtime::HostPressureProbe;
use foreman_store::{LaneRecord, Store, format_rfc3339_utc};
use tokio::sync::{Mutex as TokioMutex, Notify};

use crate::config::GovernorConfig;
use crate::error::ForemandResult;
use crate::peer::Clock;

mod admission;
mod pressure;
mod routes;
mod slots;

#[cfg(test)]
mod tests;

pub use admission::is_coding_lane_state;
pub use routes::ResolvedRoute;
pub use slots::{MAX_SLOT_WAIT_TIMEOUT_MS, SlotAcquireStep, SlotLeaseRequest};

use pressure::PressureTracker;

/// Global resource governor enforcing host pressure gating, global & per-repo lane caps,
/// cross-repo route failover, and the durable build slot semaphore.
pub struct ResourceGovernor {
    config: GovernorConfig,
    store: Store,
    clock: Arc<dyn Clock>,
    probe: Arc<dyn HostPressureProbe>,
    pressure: Mutex<PressureTracker>,
    slot_notify: Arc<Notify>,
    slot_waiters: Arc<AtomicUsize>,
    admission_lock: TokioMutex<()>,
}

impl ResourceGovernor {
    pub fn new(
        config: GovernorConfig,
        store: Store,
        clock: Arc<dyn Clock>,
        probe: Arc<dyn HostPressureProbe>,
    ) -> Self {
        let pressure = Mutex::new(PressureTracker::initial(
            probe.as_ref(),
            &config,
            clock.now_unix(),
        ));
        Self {
            config,
            store,
            clock,
            probe,
            pressure,
            slot_notify: Arc::new(Notify::new()),
            slot_waiters: Arc::new(AtomicUsize::new(0)),
            admission_lock: TokioMutex::new(()),
        }
    }

    pub fn config(&self) -> &GovernorConfig {
        &self.config
    }

    /// Builds the typed [`GovernorStatusView`] included in `foremand` `status` responses.
    pub async fn status_view(&self) -> ForemandResult<GovernorStatusView> {
        let lanes = self.store.list_active_lanes(None).await?;
        self.status_view_with_lanes(&lanes).await
    }

    pub(crate) async fn status_view_with_lanes(
        &self,
        active: &[LaneRecord],
    ) -> ForemandResult<GovernorStatusView> {
        let now = self.clock.now_unix();
        let (snap, sampled_at_unix) = self.current_pressure();
        let pressure = HostPressureView {
            level: snap.level,
            total_bytes: snap.total_bytes,
            available_bytes: snap.available_bytes,
            free_ratio: snap.free_ratio(),
            swap_used_bytes: snap.swap_used_bytes,
            raw_level: snap.raw_level,
            sampled_at: format_rfc3339_utc(sampled_at_unix),
            cpu_load_1m: snap.cpu_load_1m,
            cpu_cores: snap.cpu_cores,
        };
        let active_lanes = active.len() as u32;
        let active_coding_lanes = active
            .iter()
            .filter(|l| is_coding_lane_state(l.state))
            .count() as u32;
        let build_slots = self.slot_status(SlotKind::Build).await?;
        let active_route_exhaustions = self
            .store
            .list_active_route_exhaustions(now)
            .await?
            .into_iter()
            .map(|r| RouteExhaustionView {
                route: r.route,
                reason: r.reason,
                reset_at: r.reset_at,
                marked_at: r.marked_at,
            })
            .collect();

        Ok(GovernorStatusView {
            pressure,
            max_lanes: self.config.max_lanes,
            active_lanes,
            max_active_coding: self.config.max_active_coding,
            active_coding_lanes,
            build_slots,
            active_route_exhaustions,
        })
    }
}
