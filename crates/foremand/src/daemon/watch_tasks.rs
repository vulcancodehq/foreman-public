use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::lifecycle::{LaneLifecycle, LaneMonitor};
use crate::sidecar::SidecarEndpoints;
use crate::sync::SyncContext;

use super::runtime::{PeriodicTicks, report_maintenance_result};
use super::sidecar_events::SidecarWatcher;

const WATCH_TICK: Duration = Duration::from_secs(5);

pub(super) struct WatchTasks {
    lanes: Mutex<LaneMonitor>,
    sidecars: Mutex<SidecarWatcher>,
}

impl WatchTasks {
    pub(super) fn new(endpoints: &SidecarEndpoints) -> Self {
        Self {
            lanes: Mutex::default(),
            sidecars: Mutex::new(SidecarWatcher::new(endpoints)),
        }
    }

    pub(super) async fn observe(
        &self,
        core: &DaemonCore,
        sync: Option<&SyncContext>,
    ) -> ForemandResult<()> {
        let lane = async { self.lanes.lock().await.check_once(core).await };
        let sidecars = async {
            if let Some(sync) = sync {
                Box::pin(self.sidecars.lock().await.check_once(sync)).await?;
            }
            Ok(())
        };
        let (lane, sidecars): (_, ForemandResult<()>) = tokio::join!(lane, sidecars);
        lane.and(sidecars)
    }

    pub(super) fn spawn(
        self: Arc<Self>,
        core: Arc<DaemonCore>,
        sync: Option<Arc<SyncContext>>,
        lifecycle: Option<Arc<LaneLifecycle>>,
        stop: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = PeriodicTicks::new(WATCH_TICK, stop.clone());
            while ticks.next().await {
                if let Some(result) = ticks
                    .run(Box::pin(self.observe(&core, sync.as_deref())))
                    .await
                {
                    report_maintenance_result("watch events", result);
                }
                if let Some(lifecycle) = &lifecycle {
                    lifecycle.queued_launches.check_once(lifecycle, &stop).await;
                }
            }
        })
    }
}
