use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use foreman_store::RepoRecord;
use tokio::sync::{Mutex, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tracing::{debug, warn};

use super::runtime::{PeriodicTicks, report_maintenance_result, until_shutdown};
use crate::error::{ForemandError, ForemandResult};
use crate::sync::{
    CatchupReason, DeltaSyncReport, DeltaSyncer, SleepWakeDetector, SyncContext, SyncSweepReport,
    TimeSource,
};

const WEBHOOK_DELIVERY_RETENTION_SECS: i64 = 7 * 86_400;
const WEBHOOK_DELIVERY_PRUNE_INTERVAL_SECS: i64 = 3_600;
const BOOT_SYNC_CONCURRENCY: usize = 4;

struct CatchupState {
    detector: SleepWakeDetector,
    last_sync_at_by_repo: HashMap<String, i64>,
    last_delivery_prune_at: Option<i64>,
}

/// Coordinates per-repository silence tracking and sleep-wake catch-up sweeps.
pub struct CatchupCoordinator {
    state: Mutex<CatchupState>,
}

impl CatchupCoordinator {
    pub fn new(time: Arc<dyn TimeSource>, catchup_silence_secs: u64) -> Self {
        Self::with_detector(SleepWakeDetector::new(time, catchup_silence_secs))
    }

    pub fn with_detector(detector: SleepWakeDetector) -> Self {
        Self {
            state: Mutex::new(CatchupState {
                detector,
                last_sync_at_by_repo: HashMap::new(),
                last_delivery_prune_at: None,
            }),
        }
    }

    /// Runs an unconditional boot catch-up sweep across all registered repositories.
    pub async fn sync_all_boot(&self, syncer: &DeltaSyncer, ctx: &SyncContext) -> SyncSweepReport {
        let report = syncer.sync_all_repos(ctx).await;
        self.record_successes(&report.succeeded).await;
        report
    }

    async fn record_successes(&self, succeeded: &[DeltaSyncReport]) {
        if !succeeded.is_empty() {
            let mut st = self.state.lock().await;
            let finished_wall = st.detector.wall_unix();
            for ok in succeeded {
                st.last_sync_at_by_repo
                    .insert(ok.repo.clone(), finished_wall);
            }
        }
    }

    pub(super) fn spawn(
        self: Arc<Self>,
        syncer: Arc<DeltaSyncer>,
        ctx: Arc<SyncContext>,
        pending: watch::Sender<BTreeSet<String>>,
        mut stop: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            self.sync_boot(&syncer, &ctx, pending, &mut stop).await;
            let mut ticks = PeriodicTicks::new(ctx.core.config.sync_tick_interval, stop);
            while ticks.next().await {
                match ticks.run(Box::pin(self.tick(&syncer, &ctx))).await {
                    Some(Ok(sweep)) => {
                        for failure in sweep.failed {
                            warn!(
                                repo = %failure.repo,
                                error = %failure.error,
                                "background delta catch-up sync failed for repository"
                            );
                        }
                    }
                    Some(Err(err)) => warn!(error = %err, "background delta catch-up tick failed"),
                    None => break,
                }
            }
        })
    }

    async fn sync_boot(
        &self,
        syncer: &Arc<DeltaSyncer>,
        ctx: &Arc<SyncContext>,
        pending: watch::Sender<BTreeSet<String>>,
        stop: &mut watch::Receiver<bool>,
    ) {
        let mut repos = pending.borrow().clone().into_iter();
        let mut fetch = JoinSet::new();
        let mut syncing = HashMap::new();
        while !*stop.borrow() {
            for repo in repos.by_ref().take(BOOT_SYNC_CONCURRENCY - fetch.len()) {
                let syncer = Arc::clone(syncer);
                let ctx = Arc::clone(ctx);
                let name = repo.clone();
                let task = fetch.spawn(async move {
                    let report = syncer.sync_repo(&ctx, &name).await;
                    ctx.settle_follow_ups(std::slice::from_ref(&name)).await;
                    report
                });
                syncing.insert(task.id(), repo);
            }
            let Some(joined) = until_shutdown(stop, fetch.join_next_with_id())
                .await
                .flatten()
            else {
                break;
            };
            self.finish_boot_repo(joined, &mut syncing, &pending).await;
        }
        fetch.shutdown().await;
    }

    async fn finish_boot_repo(
        &self,
        joined: Result<(Id, ForemandResult<DeltaSyncReport>), JoinError>,
        syncing: &mut HashMap<Id, String>,
        pending: &watch::Sender<BTreeSet<String>>,
    ) {
        let (id, result) = match joined {
            Ok(pair) => pair,
            Err(err) => (
                err.id(),
                Err(ForemandError::TaskJoin(format!(
                    "startup delta sync: {err}"
                ))),
            ),
        };
        let Some(repo) = syncing.remove(&id) else {
            return;
        };
        match result {
            Ok(report) => self.record_successes(&[report]).await,
            Err(err) => warn!(
                repo, error = %err, "initial startup delta sync failed for repository"
            ),
        }
        pending.send_modify(|repos| {
            repos.remove(&repo);
        });
    }

    /// Syncs repositories due to host wake or individual webhook silence. Retains the
    /// sleep-wake baseline while elevated host pressure suppresses syncing.
    pub async fn tick(
        &self,
        syncer: &DeltaSyncer,
        ctx: &SyncContext,
    ) -> ForemandResult<SyncSweepReport> {
        let repos = ctx.core.store.list_repos().await?;
        let webhooks = ctx.core.webhook_stats.last_delivery_by_repo();
        let (prune_cutoff, due) = {
            let mut state = self.state.lock().await;
            let suppress_sync = ctx.core.governor.should_suppress_background_sync();
            if suppress_sync {
                debug!(
                    level = %ctx.core.governor.pressure_level(),
                    "skipping speculative delta catch-up sync under elevated memory pressure"
                );
            }
            state.plan_tick(&repos, &webhooks, suppress_sync)
        };
        if let Some(cutoff) = prune_cutoff {
            report_maintenance_result(
                "prune_webhook_deliveries",
                ctx.core.store.prune_webhook_deliveries(cutoff).await,
            );
        }

        if due.is_empty() {
            return Ok(SyncSweepReport::default());
        }

        let due_repos: Vec<String> = due
            .iter()
            .map(|(repo, reason)| {
                debug!(repo = %repo, ?reason, "triggering per-repo delta catch-up sync");
                repo.clone()
            })
            .collect();
        Ok(self.sync_due(syncer, ctx, &due_repos).await)
    }

    async fn sync_due(
        &self,
        syncer: &DeltaSyncer,
        ctx: &SyncContext,
        repos: &[String],
    ) -> SyncSweepReport {
        let report = syncer.sync_repos(ctx, repos).await;
        ctx.settle_follow_ups(repos).await;
        self.record_successes(&report.succeeded).await;
        report
    }
}

impl CatchupState {
    fn plan_tick(
        &mut self,
        repos: &[RepoRecord],
        webhooks: &HashMap<String, i64>,
        suppress_sync: bool,
    ) -> (Option<i64>, Vec<(String, CatchupReason)>) {
        let registered: HashSet<_> = repos.iter().map(|repo| repo.repo.as_str()).collect();
        self.last_sync_at_by_repo
            .retain(|repo, _| registered.contains(repo.as_str()));

        let sample = self.detector.sample();
        let prune_cutoff = self.prune_cutoff(sample.wall_unix);
        if suppress_sync {
            return (prune_cutoff, Vec::new());
        }

        let watermarks = repos.iter().map(|repo| {
            let webhook = webhooks.get(&repo.repo).copied();
            let sync = self
                .last_sync_at_by_repo
                .get(&repo.repo)
                .copied()
                .or(repo.last_sync_at);
            (repo.repo.as_str(), webhook.max(sync))
        });
        let due = self.detector.preview_repos(sample, watermarks);
        self.detector.advance(sample);
        (prune_cutoff, due)
    }

    fn prune_cutoff(&mut self, wall_now: i64) -> Option<i64> {
        let prune = self.last_delivery_prune_at.is_none_or(|last| {
            wall_now < last || wall_now.saturating_sub(last) >= WEBHOOK_DELIVERY_PRUNE_INTERVAL_SECS
        });
        if prune {
            self.last_delivery_prune_at = Some(wall_now);
        }
        prune.then_some(wall_now.saturating_sub(WEBHOOK_DELIVERY_RETENTION_SECS))
    }
}

#[cfg(test)]
mod tests {
    use foreman_test_support::AtomicClock;

    use super::*;

    struct WakeTime(AtomicClock);

    impl TimeSource for WakeTime {
        fn monotonic_secs(&self) -> u64 {
            0
        }

        fn wall_unix(&self) -> i64 {
            self.0.get()
        }
    }

    #[test]
    fn preview_and_pressure_suppression_leave_wake_pending() {
        let time = Arc::new(WakeTime(AtomicClock::new(1_000)));
        let coordinator = CatchupCoordinator::new(time.clone(), 60);
        let mut state = coordinator.state.into_inner();
        let repos = [RepoRecord {
            repo: "acme/app".to_owned(),
            checkout_path: None,
            default_branch: "main".to_owned(),
            default_sha: None,
            config_yaml: None,
            config_sha: None,
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: Some(time.wall_unix()),
        }];
        time.0.advance(20);
        let expected = [(
            "acme/app".to_owned(),
            CatchupReason::WallClockJump { drift_secs: 20 },
        )];
        let webhooks = HashMap::new();
        for _ in 0..2 {
            let sample = state.detector.sample();
            assert_eq!(
                state
                    .detector
                    .preview_repos(sample, [("acme/app", repos[0].last_sync_at)]),
                expected
            );
            assert!(state.plan_tick(&repos, &webhooks, true).1.is_empty());
        }
        assert_eq!(state.plan_tick(&repos, &webhooks, false).1, expected);
        assert!(state.plan_tick(&repos, &webhooks, false).1.is_empty());
    }
}
