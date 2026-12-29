use std::fmt::Display;
use std::future::{Future, pending};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout_at};
use tracing::warn;

use super::reconciler::ReconcilerTask;
use super::watch_tasks::WatchTasks;
use super::{CatchupCoordinator, ForemandBuilder};
use crate::config::DaemonConfig;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::ingress::webhook::WebhookDeliveries;
use crate::lifecycle::LaneLifecycle;
use crate::sync::{DeltaSyncer, SyncContext, SyncSweepReport};

const MAINTENANCE_TICK: Duration = Duration::from_secs(300);

pub(super) fn spawn_maintenance_loop(
    core: Arc<DaemonCore>,
    lifecycle: Option<Arc<LaneLifecycle>>,
    stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut prewarm = JoinSet::new();
        if let Some(lifecycle) = &lifecycle {
            let (core, lifecycle) = (Arc::clone(&core), Arc::clone(lifecycle));
            prewarm.spawn(prewarm_moved_bases(core, lifecycle, stop.clone()));
        }
        let mut ticks = PeriodicTicks::new(MAINTENANCE_TICK, stop);
        loop {
            if let Some(lifecycle) = &lifecycle
                && let Some(result) = ticks.run(lifecycle.prune_lane_observability()).await
            {
                report_maintenance_result("prune_lane_observability", result);
            }
            if !ticks.next().await {
                break;
            }
            maintain_store(&core).await;
        }
        prewarm.join_next().await;
    })
}

/// Builds the base of each repository whose default head moves, one at a time, then removes its old
/// bases. Shutdown cancels a build or removal, but waits for lane grants, whose blocking walk cannot
/// be cancelled.
async fn prewarm_moved_bases(
    core: Arc<DaemonCore>,
    lifecycle: Arc<LaneLifecycle>,
    mut stop: watch::Receiver<bool>,
) {
    while let Some(repo) = until_shutdown(&mut stop, core.moved_default_heads.next()).await {
        let Some(built) = until_shutdown(&mut stop, lifecycle.prewarm_base(&repo)).await else {
            return;
        };
        match built {
            Ok(Some(base)) => {
                let granted = grant_and_prune(&lifecycle, &repo, &base.base_sha, &mut stop).await;
                base.log(&repo, granted);
            }
            Ok(None) => {}
            Err(error) => {
                warn!(repo, %error, "base pre-warm failed; the next launch builds the base");
            }
        }
    }
}

/// Returns how long the lane grants took.
async fn grant_and_prune(
    lifecycle: &LaneLifecycle,
    repo: &str,
    built_sha: &str,
    stop: &mut watch::Receiver<bool>,
) -> Duration {
    let granting = Instant::now();
    lifecycle.grant_lane_code_access().await;
    let granted = granting.elapsed();
    let prune = lifecycle.prune_stale_base_trees(repo, built_sha);
    if let Some(Err(error)) = until_shutdown(stop, prune).await {
        warn!(repo, %error, "stale base trees were not all removed");
    }
    granted
}

async fn maintain_store(core: &DaemonCore) {
    let now = core.clock.now_unix();
    report_maintenance_result(
        "prune_expired_route_exhaustions",
        core.store.prune_expired_route_exhaustions(now).await,
    );
    report_maintenance_result(
        "prune_expired_pending_revocations",
        core.store.prune_expired_pending_revocations(now).await,
    );
    report_maintenance_result(
        "prune_expired_capability_revocations",
        core.store.prune_expired_capability_revocations(now).await,
    );
    report_maintenance_result(
        "prune_expired_slots",
        core.governor.prune_expired_slots().await,
    );
    report_maintenance_result(
        "wal_checkpoint_passive",
        core.store.wal_checkpoint_passive().await,
    );
}

pub(super) fn report_maintenance_result<T>(operation: &str, result: Result<T, impl Display>) {
    if let Err(error) = result {
        warn!(operation, %error, "daemon maintenance failed");
    }
}

pub(super) fn spawn_pressure_poll_loop(
    core: Arc<DaemonCore>,
    stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let period = Duration::from_secs(core.config.governor.pressure_poll_interval_secs.max(1));
    tokio::spawn(async move {
        let mut ticks = PeriodicTicks::new(period, stop);
        while ticks.next().await {
            if let Some(Err(err)) = ticks.run(core.governor.poll_pressure(&core)).await {
                warn!(error = %err, "background host pressure poll failed");
            }
        }
    })
}

pub(super) async fn until_shutdown<F: Future>(
    stop: &mut watch::Receiver<bool>,
    work: F,
) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|requested| *requested) => None,
        result = work => Some(result),
    }
}

pub(super) struct PeriodicTicks {
    interval: Interval,
    stop: watch::Receiver<bool>,
}

impl PeriodicTicks {
    pub(super) fn new(period: Duration, stop: watch::Receiver<bool>) -> Self {
        let mut interval = interval_at(Instant::now() + period, period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self { interval, stop }
    }

    pub(super) async fn next(&mut self) -> bool {
        until_shutdown(&mut self.stop, self.interval.tick())
            .await
            .is_some()
    }

    pub(super) async fn run<F: Future>(&mut self, work: F) -> Option<F::Output> {
        until_shutdown(&mut self.stop, work).await
    }
}

/// Live handle to the full multi-project `foremand` daemon.
pub struct ForemandDaemon {
    pub(super) core: Arc<DaemonCore>,
    pub(super) lifecycle: Option<Arc<LaneLifecycle>>,
    pub(super) sync_ctx: Option<Arc<SyncContext>>,
    pub(super) delta_syncer: Option<Arc<DeltaSyncer>>,
    pub(super) catchup: Arc<CatchupCoordinator>,
    pub(super) socket_path: PathBuf,
    pub(super) lane_socket_path: Option<PathBuf>,
    pub(super) webhook_addr: Option<SocketAddr>,
    pub(super) shutdown_tx: watch::Sender<bool>,
    pub(super) rpc_task: Option<JoinHandle<std::io::Result<()>>>,
    pub(super) lane_rpc_task: Option<JoinHandle<std::io::Result<()>>>,
    pub(super) webhook_task: Option<JoinHandle<std::io::Result<()>>>,
    pub(super) webhook_deliveries: Option<Arc<WebhookDeliveries>>,
    pub(super) sync_task: Option<JoinHandle<()>>,
    pub(super) retry_task: Option<JoinHandle<()>>,
    pub(super) maintenance_task: Option<JoinHandle<()>>,
    pub(super) pressure_task: Option<JoinHandle<()>>,
    pub(super) watch_tasks: Arc<WatchTasks>,
    pub(super) watch_task: Option<JoinHandle<()>>,
    pub(super) reconciler: Option<ReconcilerTask>,
}

impl ForemandDaemon {
    pub fn builder(config: DaemonConfig) -> ForemandBuilder {
        ForemandBuilder::new(config)
    }

    pub fn core(&self) -> &Arc<DaemonCore> {
        &self.core
    }

    pub fn try_lifecycle(&self) -> Option<&Arc<LaneLifecycle>> {
        self.lifecycle.as_ref()
    }

    pub fn sync_context(&self) -> Option<&Arc<SyncContext>> {
        self.sync_ctx.as_ref()
    }

    pub fn delta_syncer(&self) -> Option<&Arc<DeltaSyncer>> {
        self.delta_syncer.as_ref()
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn lane_socket_path(&self) -> Option<&Path> {
        self.lane_socket_path.as_deref()
    }

    pub const fn webhook_addr(&self) -> Option<SocketAddr> {
        self.webhook_addr
    }

    /// Executes one deterministic per-repository catch-up tick using the shared
    /// [`CatchupCoordinator`] (identical to the background timer loop).
    pub async fn trigger_catchup_tick(&self) -> ForemandResult<Option<SyncSweepReport>> {
        let (Some(syncer), Some(ctx)) = (self.delta_syncer.as_ref(), self.sync_ctx.as_ref()) else {
            return Ok(None);
        };
        Ok(Some(self.catchup.tick(syncer, ctx).await?))
    }

    /// Runs one observation and queued-admission pass using the daemon's clock and sidecars, then
    /// everything due on the wake schedule, and waits for it.
    pub async fn trigger_watch_tick(&self) -> ForemandResult<()> {
        let result = Box::pin(
            self.watch_tasks
                .observe(&self.core, self.sync_ctx.as_deref()),
        )
        .await;
        if let Some(lifecycle) = &self.lifecycle {
            lifecycle
                .queued_launches
                .check_once(lifecycle, &self.shutdown_tx.subscribe())
                .await;
        }
        if let Some(reconciler) = &self.reconciler {
            reconciler.run_due().await;
        }
        result
    }

    /// Waits until any critical server task (founder RPC, lane RPC, or webhook server) exits,
    /// reporting unexpected errors.
    pub async fn wait_fatal_exit(&mut self) -> ForemandResult<()> {
        if self.rpc_task.is_none() && self.lane_rpc_task.is_none() && self.webhook_task.is_none() {
            return Ok(());
        }
        let (label, result) = tokio::select! {
            result = wait_server_task(&mut self.rpc_task) => {
                self.rpc_task = None;
                ("rpc server", result)
            }
            result = wait_server_task(&mut self.lane_rpc_task) => {
                self.lane_rpc_task = None;
                ("lane rpc server", result)
            }
            result = wait_server_task(&mut self.webhook_task) => {
                self.webhook_task = None;
                ("webhook server", result)
            }
        };
        result.map_err(|err| ForemandError::TaskJoin(format!("{label} task: {err}")))??;
        Ok(())
    }

    /// Coordinated graceful shutdown in strict order:
    /// 1. Stop accepting new webhooks and RPCs, drain active handlers and finish or release
    ///    webhook deliveries in progress.
    /// 2. Cancel and drain background loops and configured PR checks.
    /// 3. Shut down [`LaneLifecycle`] (exit watchers, optional stop-on-shutdown, reclaimer).
    /// 4. Shut down [`DaemonCore`] (flush and close SQLite WAL).
    pub async fn shutdown(mut self) -> ForemandResult<()> {
        let _ = self.shutdown_tx.send(true);
        if let Some(ctx) = &self.sync_ctx {
            ctx.abort_pr_checks();
            ctx.stop_visual_qa();
        }
        let grace = self.core.config.default_stop_grace;

        let mut server_err = stop_webhooks(
            self.webhook_task.take(),
            self.webhook_deliveries.take(),
            grace,
        )
        .await;
        for (label, task) in [
            ("rpc server", self.rpc_task.take()),
            ("lane rpc server", self.lane_rpc_task.take()),
        ] {
            if let Some(err) = drain_io_task(label, task, grace).await
                && server_err.is_none()
            {
                server_err = Some(err);
            }
        }
        for (label, task) in [
            ("background sync", self.sync_task.take()),
            ("revocation retry", self.retry_task.take()),
            ("maintenance", self.maintenance_task.take()),
            ("pressure poll", self.pressure_task.take()),
            ("watch events", self.watch_task.take()),
        ] {
            drain_task(label, task, grace).await;
        }
        if let Some(reconciler) = self.reconciler.take() {
            reconciler.stopped().await;
        }

        if let Some(ctx) = &self.sync_ctx {
            ctx.shutdown_pr_checks().await;
        }

        let lifecycle_res = match self.lifecycle.take() {
            Some(lc) => lc.shutdown().await,
            None => Ok(()),
        };
        let core_res = self.core.shutdown().await;

        lifecycle_res?;
        core_res?;
        if let Some(err) = server_err {
            return Err(err);
        }
        Ok(())
    }
}

async fn wait_server_task(
    task: &mut Option<JoinHandle<std::io::Result<()>>>,
) -> Result<std::io::Result<()>, JoinError> {
    match task {
        Some(handle) => handle.await,
        None => pending().await,
    }
}

/// Drains the webhook server and its deliveries within `grace`. Deliveries still running after nine
/// tenths of it are interrupted, which leaves time to release their rows.
async fn stop_webhooks(
    mut server: Option<JoinHandle<std::io::Result<()>>>,
    deliveries: Option<Arc<WebhookDeliveries>>,
    grace: Duration,
) -> Option<ForemandError> {
    const LABEL: &str = "webhook server";
    let deliveries = deliveries?;
    let deadline = Instant::now() + grace;
    let interrupt_at = deadline - grace / 10;
    let mut failure = None;
    let finished = timeout_at(interrupt_at, async {
        if let Some(task) = &mut server {
            failure = server_failure(LABEL, task.await);
            server = None;
        }
        deliveries.idle().await;
    })
    .await;
    deliveries.interrupt();
    if finished.is_ok() {
        return failure;
    }
    let (late_failure, released) = tokio::join!(
        drain_io_task(LABEL, server, deadline - Instant::now()),
        timeout_at(deadline, deliveries.idle()),
    );
    if released.is_err() {
        warn!("webhook deliveries unfinished at the shutdown deadline");
    }
    failure.or(late_failure)
}

fn server_failure(
    label: &str,
    ended: Result<std::io::Result<()>, JoinError>,
) -> Option<ForemandError> {
    match ended {
        Ok(Ok(())) => None,
        Ok(Err(io_err)) => Some(ForemandError::Io(io_err)),
        Err(join_err) => Some(ForemandError::TaskJoin(format!("{label} task: {join_err}"))),
    }
}

async fn drain_io_task(
    label: &str,
    task: Option<JoinHandle<std::io::Result<()>>>,
    grace: Duration,
) -> Option<ForemandError> {
    let mut task = task?;
    match tokio::time::timeout(grace, &mut task).await {
        Ok(ended) => server_failure(label, ended),
        Err(_) => {
            warn!("{label} shutdown exceeded grace period; aborting");
            task.abort();
            let _ = task.await;
            None
        }
    }
}

async fn drain_task(label: &str, task: Option<JoinHandle<()>>, grace: Duration) {
    if let Some(mut task) = task
        && tokio::time::timeout(grace, &mut task).await.is_err()
    {
        warn!("{label} task shutdown exceeded grace period; aborting");
        task.abort();
        let _ = task.await;
    }
}

impl Drop for ForemandDaemon {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(ctx) = &self.sync_ctx {
            ctx.abort_pr_checks();
            ctx.stop_visual_qa();
        }
        if let Some(reconciler) = &self.reconciler {
            reconciler.abort();
        }
        if let Some(ref lc) = self.lifecycle {
            lc.signal_shutdown();
        }
        if let Some(deliveries) = &self.webhook_deliveries {
            deliveries.interrupt();
        }
        for task in [
            self.webhook_task.take(),
            self.rpc_task.take(),
            self.lane_rpc_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        for task in [
            self.sync_task.take(),
            self.retry_task.take(),
            self.maintenance_task.take(),
            self.pressure_task.take(),
            self.watch_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
    }
}
