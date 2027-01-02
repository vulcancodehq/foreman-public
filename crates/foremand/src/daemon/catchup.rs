use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use foreman_store::RepoRecord;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, Id, JoinError, JoinHandle, JoinSet};
use tracing::{debug, warn};

use super::runtime::{PeriodicTicks, report_maintenance_result};
use crate::error::{ForemandError, ForemandResult};
use crate::ingress::RepoActivity;
use crate::sync::{
    CatchupReason, DeltaSyncReport, DeltaSyncer, SleepWakeDetector, SyncContext, SyncRepoFailure,
    SyncSweepReport, TimeSource,
};

const WEBHOOK_DELIVERY_RETENTION_SECS: i64 = 7 * 86_400;
const WEBHOOK_DELIVERY_PRUNE_INTERVAL_SECS: i64 = 3_600;
const MAX_RUNNING_SYNCS: usize = 4;

struct CatchupState {
    detector: SleepWakeDetector,
    syncs: HashMap<String, RepoSync>,
    /// Due repositories in the order they start. A running one starts again once it ends.
    queue: VecDeque<String>,
    last_delivery_prune_at: Option<i64>,
}

#[derive(Default)]
struct RepoSync {
    started_at: Option<i64>,
    /// When the last sync ended, whatever its result. A failed one is retried on its backoff.
    finished_at: Option<i64>,
    /// Stays set after the sync's task ends, until its result has been handled.
    running: bool,
}

/// The startup syncs, and the first syncs of repositories registered since, that commands wait for,
/// and those that `lint` cannot rely on.
#[derive(Default)]
pub(crate) struct BootSync {
    pending: BTreeSet<String>,
    /// Why each repository has not synced since startup. Its next successful sync removes it.
    unsynced: BTreeMap<String, String>,
}

impl BootSync {
    pub(crate) fn is_pending(&self, repo: Option<&str>) -> bool {
        match repo {
            Some(repo) => self.pending.contains(repo),
            None => !self.pending.is_empty(),
        }
    }

    pub(crate) fn failure(&self, repo: Option<&str>) -> Option<&str> {
        match repo {
            Some(repo) => self.unsynced.get(repo),
            None => self.unsynced.values().next(),
        }
        .map(String::as_str)
    }

    fn pause_pending(&mut self) -> bool {
        let paused = std::mem::take(&mut self.pending);
        let changed = !paused.is_empty();
        let reason = "paused until the GitHub quota resets";
        self.unsynced
            .extend(paused.into_iter().map(|repo| (repo, reason.to_owned())));
        changed
    }

    /// Ignores a failure after the repository has synced since startup.
    fn finish(&mut self, repo: &str, error: Option<String>) -> bool {
        let was_pending = self.pending.remove(repo);
        let was_unsynced = self.unsynced.remove(repo).is_some();
        let changed = was_pending || was_unsynced;
        if let Some(error) = error.filter(|_| changed) {
            self.unsynced.insert(repo.to_owned(), error);
        }
        changed
    }
}

/// Decides when repositories sync and runs the syncs, several at once but one per repository.
pub struct CatchupCoordinator {
    state: Mutex<CatchupState>,
    boot_sync: watch::Sender<BootSync>,
    registered: Notify,
}

impl CatchupCoordinator {
    pub fn new(time: Arc<dyn TimeSource>, catchup_silence_secs: u64) -> Self {
        Self::with_detector(SleepWakeDetector::new(time, catchup_silence_secs))
    }

    pub fn with_detector(detector: SleepWakeDetector) -> Self {
        Self {
            state: Mutex::new(CatchupState {
                detector,
                syncs: HashMap::new(),
                queue: VecDeque::new(),
                last_delivery_prune_at: None,
            }),
            boot_sync: watch::Sender::default(),
            registered: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, CatchupState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues the startup sync of `repos`, which ignores host pressure because commands wait for
    /// it.
    pub(super) fn queue_boot(&self, repos: BTreeSet<String>) {
        self.state().queue.extend(repos.iter().cloned());
        self.boot_sync.send_replace(BootSync {
            pending: repos,
            unsynced: BTreeMap::new(),
        });
    }

    /// Starts the first sync of a repository registered since startup, and makes commands wait for
    /// it like a startup sync. Does nothing once a sync of the repository has ended.
    pub(crate) fn queue_registered(&self, repo: &str) {
        let mut state = self.state();
        let sync = state.syncs.get(repo);
        if sync.is_some_and(|sync| sync.finished_at.is_some()) {
            return;
        }
        let running = sync.is_some_and(|sync| sync.running);
        if !running && !state.queue.iter().any(|queued| queued == repo) {
            state.queue.push_back(repo.to_owned());
        }
        self.boot_sync
            .send_if_modified(|boot| boot.pending.insert(repo.to_owned()));
        drop(state);
        self.registered.notify_one();
    }

    pub(crate) fn boot_sync(&self) -> watch::Receiver<BootSync> {
        self.boot_sync.subscribe()
    }

    pub(super) fn spawn(
        self: Arc<Self>,
        syncer: Arc<DeltaSyncer>,
        ctx: Arc<SyncContext>,
        stop: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let interval = ctx.core.config.sync_tick_interval;
            let mut ticks = PeriodicTicks::new(interval, stop.clone());
            let mut syncs = RunningSyncs::new(&self, &ctx);
            while !*stop.borrow() {
                syncs.start_queued(&syncer);
                tokio::select! {
                    biased;
                    Some(ended) = syncs.tasks.join_next_with_id() => {
                        syncs.finish(ended);
                    }
                    () = self.registered.notified() => {}
                    running = ticks.next() => {
                        if !running {
                            break;
                        }
                        match ticks.run(self.observe(&ctx)).await {
                            Some(Ok(activity)) => syncs.queue_and_start(&syncer, activity.queue()),
                            Some(Err(err)) => {
                                warn!(error = %err, "background delta catch-up tick failed");
                            }
                            None => break,
                        }
                    }
                }
            }
            syncs.tasks.shutdown().await;
        })
    }

    /// Queues what is due now and, in the same step, starts as much of it as may run. Then runs the
    /// rest of the queue as syncs end and waits for the syncs it started.
    pub async fn tick(
        &self,
        syncer: &Arc<DeltaSyncer>,
        ctx: &Arc<SyncContext>,
    ) -> ForemandResult<SyncSweepReport> {
        let activity = self.observe(ctx).await?;
        let mut syncs = RunningSyncs::new(self, ctx);
        let mut report = SyncSweepReport::default();
        syncs.queue_and_start(syncer, activity.queue());
        while let Some(ended) = syncs.tasks.join_next_with_id().await {
            match syncs.finish(ended) {
                Some(Ok(synced)) => report.succeeded.push(synced),
                Some(Err(failure)) => report.failed.push(failure),
                None => {}
            }
            syncs.start_queued(syncer);
        }
        Ok(report)
    }

    /// Prunes old webhook deliveries when that is due, then reads what decides which repositories
    /// are due.
    async fn observe(&self, ctx: &SyncContext) -> ForemandResult<RepoActivities> {
        let core = &ctx.core;
        let prune_cutoff = self.state().prune_cutoff();
        if let Some(cutoff) = prune_cutoff {
            report_maintenance_result(
                "prune_webhook_deliveries",
                core.store.prune_webhook_deliveries(cutoff).await,
            );
        }
        Ok(RepoActivities {
            repos: core.store.list_repos().await?,
            webhooks: core.webhook_stats.last_delivery_by_repo(),
            retries: ctx.recovery.retry_times(),
        })
    }
}

struct RepoActivities {
    repos: Vec<RepoRecord>,
    webhooks: HashMap<String, i64>,
    retries: HashMap<String, i64>,
}

impl RepoActivities {
    /// The queueing step for [`RunningSyncs::queue_and_start`].
    fn queue(&self) -> impl FnOnce(&mut CatchupState, bool) {
        |state, suppressed| {
            if suppressed {
                debug!("catch-up syncs wait for host pressure to fall or GitHub quota to reset");
            }
            state.queue_due(&self.repos, &self.webhooks, &self.retries, suppressed);
        }
    }
}

/// The syncs one caller started. Dropping it aborts them and owes their repositories a recovery.
struct RunningSyncs<'a> {
    coordinator: &'a CatchupCoordinator,
    ctx: &'a Arc<SyncContext>,
    tasks: JoinSet<ForemandResult<DeltaSyncReport>>,
    repos: HashMap<Id, String>,
}

impl<'a> RunningSyncs<'a> {
    fn new(coordinator: &'a CatchupCoordinator, ctx: &'a Arc<SyncContext>) -> Self {
        Self {
            coordinator,
            ctx,
            tasks: JoinSet::new(),
            repos: HashMap::new(),
        }
    }

    fn start_queued(&mut self, syncer: &Arc<DeltaSyncer>) {
        self.queue_and_start(syncer, |_, _| ());
    }

    /// Holds the state lock from `queue` until the starts, so no other caller starts what `queue`
    /// added while a slot was free. `queue` and the starts get the same answer to whether critical
    /// host pressure or an exhausted GitHub quota suppresses syncs. Under an exhausted quota even
    /// startup syncs stay queued, and commands stop waiting for queued and running ones, which may
    /// be sleeping until the reset.
    fn queue_and_start(
        &mut self,
        syncer: &Arc<DeltaSyncer>,
        queue: impl FnOnce(&mut CatchupState, bool),
    ) {
        let boot_sync = &self.coordinator.boot_sync;
        let suppressed = self.ctx.core.governor.should_suppress_background_sync();
        let mut state = self.coordinator.state();
        let quota_paused = self.ctx.quota_pause.covers(state.detector.wall_unix());
        queue(&mut state, suppressed || quota_paused);
        if quota_paused {
            boot_sync.send_if_modified(BootSync::pause_pending);
            self.ctx.core.release_relation_waits();
            return;
        }
        while let Some(repo) =
            state.next_start(|repo| !suppressed || boot_sync.borrow().is_pending(Some(repo)))
        {
            let (syncer, ctx, name) = (Arc::clone(syncer), Arc::clone(self.ctx), repo.clone());
            self.start(repo, async move { syncer.sync_repo(&ctx, &name).await });
        }
    }

    fn start(
        &mut self,
        repo: String,
        sync: impl Future<Output = ForemandResult<DeltaSyncReport>> + Send + 'static,
    ) -> AbortHandle {
        let task = self.tasks.spawn(sync);
        self.repos.insert(task.id(), repo);
        task
    }

    fn finish(
        &mut self,
        ended: Result<(Id, ForemandResult<DeltaSyncReport>), JoinError>,
    ) -> Option<Result<DeltaSyncReport, SyncRepoFailure>> {
        let cut_short = ended.is_err();
        let (id, result) = ended.unwrap_or_else(|err| {
            let error = ForemandError::TaskJoin(format!("catch-up sync: {err}"));
            (err.id(), Err(error))
        });
        let repo = self.repos.remove(&id)?;
        self.coordinator.state().finished(&repo);
        if cut_short {
            self.ctx.owe_recovery(&repo);
        }
        let error = result.as_ref().err().map(ToString::to_string);
        self.coordinator
            .boot_sync
            .send_if_modified(|boot| boot.finish(&repo, error));
        Some(result.map_err(|error| {
            warn!(repo, %error, "catch-up sync failed for repository");
            let error = error.to_string();
            SyncRepoFailure { repo, error }
        }))
    }
}

impl Drop for RunningSyncs<'_> {
    fn drop(&mut self) {
        for repo in self.repos.values() {
            self.coordinator.state().finished(repo);
            self.ctx.owe_recovery(repo);
        }
    }
}

impl CatchupState {
    /// Queues repositories that are due. While `suppressed` it queues none and keeps the sleep-wake
    /// baseline, so a clock jump stays pending.
    fn queue_due(
        &mut self,
        repos: &[RepoRecord],
        webhooks: &HashMap<String, i64>,
        retries: &HashMap<String, i64>,
        suppressed: bool,
    ) {
        let registered: HashSet<_> = repos.iter().map(|repo| repo.repo.as_str()).collect();
        self.syncs
            .retain(|repo, sync| sync.running || registered.contains(repo.as_str()));

        if suppressed {
            return;
        }
        let sample = self.detector.sample();
        let idle = RepoSync::default();
        for repo in repos {
            let sync = self.syncs.get(&repo.repo).unwrap_or(&idle);
            let activity = RepoActivity {
                webhook: webhooks.get(&repo.repo).copied(),
                sync_started: sync.started_at.or(repo.last_sync_at),
                sync_finished: sync.finished_at.or(repo.last_sync_at),
                retry_at: retries.get(&repo.repo).copied(),
            };
            let Some(reason) = self.detector.due(sample, activity) else {
                continue;
            };
            let must_repeat = matches!(reason, CatchupReason::WallClockJump { .. });
            if (sync.running && !must_repeat) || self.queue.contains(&repo.repo) {
                continue;
            }
            debug!(repo = repo.repo, ?reason, "queued catch-up sync");
            self.queue.push_back(repo.repo.clone());
        }
        self.detector.advance(sample);
    }

    /// Takes the next queued repository that may start, if a slot is free, and marks it running.
    fn next_start(&mut self, admitted: impl Fn(&str) -> bool) -> Option<String> {
        if self.syncs.values().filter(|sync| sync.running).count() >= MAX_RUNNING_SYNCS {
            return None;
        }
        let running = |repo| self.syncs.get(repo).is_some_and(|sync| sync.running);
        let next = self
            .queue
            .iter()
            .position(|repo| admitted(repo) && !running(repo))?;
        let repo = self.queue.remove(next)?;
        let started_at = Some(self.detector.wall_unix());
        let sync = self.syncs.entry(repo.clone()).or_default();
        (sync.started_at, sync.running) = (started_at, true);
        Some(repo)
    }

    fn finished(&mut self, repo: &str) {
        let finished_at = Some(self.detector.wall_unix());
        if let Some(sync) = self.syncs.get_mut(repo) {
            (sync.finished_at, sync.running) = (finished_at, false);
        }
    }

    /// Returns the cutoff when old webhook deliveries are due for pruning.
    fn prune_cutoff(&mut self) -> Option<i64> {
        let wall_now = self.detector.wall_unix();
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
    use std::future::poll_fn;
    use std::pin::pin;
    use std::task::Poll;

    use chrono::DateTime;
    use foreman_git::RepoSlug;
    use foreman_github::{
        GitHubError, Priority, RateLimitBucket, RateLimitGovernor, RateLimitReason,
    };
    use foreman_protocol::PressureLevel;
    use foreman_runtime::{BoxFuture, StaticPressureProbe};
    use foreman_store::events::GLOBAL_EVENT_REPO;
    use foreman_test_support::AtomicClock;
    use tokio::sync::{Notify, oneshot};

    use super::*;
    use crate::ingress::{
        DeltaFetchOutcome, DeltaIssue, DeltaPull, HydratedRelations, TrackerDeltaClient,
    };
    use crate::test_support::{InertDeltaClient, test_daemon_config};
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    const START: i64 = 1_000;

    struct HostTime {
        wall: AtomicClock,
        slept: AtomicClock,
    }

    impl HostTime {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                wall: AtomicClock::new(START),
                slept: AtomicClock::new(0),
            })
        }

        fn sleep(&self, secs: i64) {
            self.wall.advance(secs);
            self.slept.advance(secs);
        }
    }

    impl TimeSource for HostTime {
        fn monotonic_secs(&self) -> u64 {
            u64::try_from(self.wall.get() - self.slept.get()).unwrap()
        }

        fn wall_unix(&self) -> i64 {
            self.wall.get()
        }
    }

    fn state(time: &Arc<HostTime>) -> CatchupState {
        let coordinator = CatchupCoordinator::new(time.clone(), 60);
        coordinator.state.into_inner().unwrap()
    }

    fn repo(name: &str) -> RepoRecord {
        RepoRecord {
            repo: name.to_owned(),
            checkout_path: None,
            default_branch: "main".to_owned(),
            default_sha: None,
            config_yaml: None,
            config_sha: None,
            release_source_json: None,
            etag_issues: None,
            etag_pulls: None,
            last_sync_at: Some(START),
        }
    }

    #[test]
    fn a_clock_jump_waits_for_critical_pressure_to_fall_and_repeats_a_running_sync() {
        let time = HostTime::new();
        let mut state = state(&time);
        let repos = [repo("acme/app")];
        time.sleep(20);
        let none = HashMap::new();
        for _ in 0..2 {
            state.queue_due(&repos, &none, &none, true);
            assert!(state.queue.is_empty());
        }
        state.queue_due(&repos, &none, &none, false);
        assert_eq!(state.next_start(|_| false), None, "pressure rose again");
        assert_eq!(state.next_start(|_| true).as_deref(), Some("acme/app"));
        state.queue_due(&repos, &none, &none, false);
        assert!(state.queue.is_empty());
    }

    #[test]
    fn webhooks_postpone_a_sync_only_up_to_the_staleness_limit_and_never_a_retry() {
        for (retry_at, expected) in [(None, 585), (Some(START + 100), 105)] {
            let time = HostTime::new();
            let mut state = state(&time);
            let retries = HashMap::from_iter(retry_at.map(|at| ("acme/app".to_owned(), at)));
            let started = (1..=60).map(|tick| tick * 15).find(|elapsed| {
                time.wall.set(START + elapsed);
                let last_webhook = START + elapsed / 50 * 50;
                let webhooks = HashMap::from([("acme/app".to_owned(), last_webhook)]);
                state.queue_due(&[repo("acme/app")], &webhooks, &retries, false);
                state.next_start(|_| true).is_some()
            });
            assert_eq!(started, Some(expected));
        }
    }

    #[test]
    fn at_most_four_repositories_run_at_once_and_each_only_once() {
        let time = HostTime::new();
        let mut state = state(&time);
        let repos: Vec<_> = ["a/1", "a/2", "a/3", "a/4", "a/5"].map(repo).into();
        let none = HashMap::new();
        for expected in [&["a/1", "a/2", "a/3", "a/4"][..], &[]] {
            time.sleep(20);
            state.queue_due(&repos, &none, &none, false);
            let started: Vec<_> = std::iter::from_fn(|| state.next_start(|_| true)).collect();
            assert_eq!(started, expected);
        }
        assert_eq!(state.queue, ["a/5", "a/1", "a/2", "a/3", "a/4"]);
        state.finished("a/1");
        assert_eq!(state.next_start(|_| true).as_deref(), Some("a/5"));
    }

    #[tokio::test]
    async fn a_sync_that_ended_keeps_its_repository_running_until_its_result_is_handled() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .start()
            .await
            .unwrap();
        let ctx = daemon.sync_context().unwrap();
        for (name, panics, slept, registered, repeats) in [
            ("acme/failed", false, 0, true, false),
            ("acme/panicked", true, 0, true, false),
            ("acme/woken", true, 20, true, true),
            ("acme/removed", true, 0, false, false),
        ] {
            let time = HostTime::new();
            let coordinator = CatchupCoordinator::new(time.clone(), 60);
            coordinator.queue_boot(BTreeSet::from([name.to_owned()]));
            let boot_sync = coordinator.boot_sync();
            let next = || coordinator.state().next_start(|_| true);
            let mut syncs = RunningSyncs::new(&coordinator, ctx);
            let sync = syncs.start(next().unwrap(), async move {
                assert!(!panics, "injected panic");
                Err(ForemandError::Broker("injected".into()))
            });
            while !sync.is_finished() {
                tokio::task::yield_now().await;
            }

            time.wall.advance(75);
            time.sleep(slept);
            let repos: Vec<_> = registered.then(|| repo(name)).into_iter().collect();
            let none = HashMap::new();
            coordinator.state().queue_due(&repos, &none, &none, false);
            assert_eq!(next(), None, "{name} would run twice");
            assert!(boot_sync.borrow().is_pending(Some(name)));

            let ended = syncs.tasks.join_next_with_id().await.unwrap();
            assert_eq!(syncs.finish(ended).unwrap().unwrap_err().repo, name);
            assert!(!boot_sync.borrow().is_pending(None), "{name}");
            assert!(boot_sync.borrow().failure(Some(name)).is_some(), "{name}");
            let owed = ctx.recovery.retry_times().contains_key(name);
            assert_eq!(owed, panics, "{name}");
            assert_eq!(next().is_some(), repeats, "{name}");
        }
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_tick_starts_what_it_queued_before_another_caller_can() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_delta_client(Arc::new(InertDeltaClient))
            .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
                PressureLevel::Normal,
            )))
            .start()
            .await
            .unwrap();
        let (ctx, syncer) = (
            daemon.sync_context().unwrap(),
            daemon.delta_syncer().unwrap(),
        );
        let never_synced = RepoRecord {
            last_sync_at: None,
            ..repo("acme/app")
        };
        ctx.core.store.upsert_repo(never_synced).await.unwrap();
        let coordinator = CatchupCoordinator::new(HostTime::new(), 60);

        let report = {
            let mut tick = pin!(coordinator.tick(syncer, ctx));
            let finished = poll_fn(|cx| {
                if let Poll::Ready(report) = tick.as_mut().poll(cx) {
                    return Poll::Ready(Some(report));
                }
                let state = coordinator.state();
                let queued_or_running =
                    !state.queue.is_empty() || state.syncs.values().any(|sync| sync.running);
                if queued_or_running {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            })
            .await;
            let mut background = RunningSyncs::new(&coordinator, ctx);
            background.start_queued(syncer);
            assert!(background.tasks.is_empty());
            match finished {
                Some(report) => report,
                None => tick.await,
            }
            .unwrap()
        };
        let failed = report.failed.iter().map(|failure| failure.repo.as_str());
        let succeeded = report.succeeded.iter().map(|synced| synced.repo.as_str());
        assert_eq!(succeeded.chain(failed).collect::<Vec<_>>(), ["acme/app"]);

        let mut syncs = RunningSyncs::new(&coordinator, ctx);
        let mut state_was_locked = false;
        syncs.queue_and_start(syncer, |state, _| {
            state.queue.push_back("acme/app".to_owned());
            state_was_locked = matches!(
                coordinator.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
        });
        assert!(state_was_locked && syncs.tasks.len() == 1);
        drop(syncs);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_exhausted_quota_holds_up_no_command_and_startup_syncs_still_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_delta_client(Arc::new(InertDeltaClient))
            .start()
            .await
            .unwrap();
        let (ctx, syncer) = (
            daemon.sync_context().unwrap(),
            daemon.delta_syncer().unwrap(),
        );
        let names = ["acme/running", "acme/waiting"];
        for name in names {
            ctx.core.store.upsert_repo(repo(name)).await.unwrap();
        }
        let time = HostTime::new();
        let coordinator = CatchupCoordinator::new(time.clone(), 60);
        coordinator.queue_boot(names.map(str::to_owned).into());
        let boot_sync = coordinator.boot_sync();
        let mut syncs = RunningSyncs::new(&coordinator, ctx);
        let running = coordinator.state().next_start(|_| true).unwrap();
        let (wake, asleep) = oneshot::channel::<()>();
        let (sync_ctx, sync_syncer) = (Arc::clone(ctx), Arc::clone(syncer));
        syncs.start(running, async move {
            asleep.await.unwrap();
            sync_syncer.sync_repo(&sync_ctx, "acme/running").await
        });

        let follow_up = ctx.core.begin_relation_follow_up(names[0]);
        let mut relations = Box::pin(ctx.core.relations_settled(names[0]));
        let waits = poll_fn(|cx| Poll::Ready(relations.as_mut().poll(cx).is_pending())).await;
        assert!(waits);

        ctx.quota_pause.extend(START + 100);
        ctx.quota_pause.extend(START + 50);
        time.wall.advance(99);
        syncs.start_queued(syncer);
        relations.await;
        drop(follow_up);
        assert_eq!(syncs.tasks.len(), 1);
        assert!(!boot_sync.borrow().is_pending(None));
        for name in names {
            assert!(boot_sync.borrow().failure(Some(name)).is_some(), "{name}");
        }

        time.wall.advance(1);
        wake.send(()).unwrap();
        syncs.start_queued(syncer);
        let mut completed = BTreeSet::new();
        while let Some(ended) = syncs.tasks.join_next_with_id().await {
            completed.insert(syncs.finish(ended).unwrap().unwrap().repo);
        }
        assert_eq!(completed, names.map(str::to_owned).into());
        assert_eq!(boot_sync.borrow().failure(None), None);

        let repeated = names[0].to_owned();
        syncs.start(repeated, async {
            Err(ForemandError::Broker("injected".into()))
        });
        let ended = syncs.tasks.join_next_with_id().await.unwrap();
        assert!(syncs.finish(ended).unwrap().is_err());
        assert_eq!(boot_sync.borrow().failure(None), None);
        drop(syncs);
        daemon.shutdown().await.unwrap();
    }

    /// Refuses its first read for quota, and signals when the ended pass reports its limits.
    struct LimitedClient {
        github: foreman_github::GitHubClient,
        reporting: Notify,
    }

    impl TrackerDeltaClient for LimitedClient {
        fn rate_limit_governor(&self) -> Option<&RateLimitGovernor> {
            self.reporting.notify_one();
            Some(self.github.governor())
        }

        fn fetch_default_branch_sha<'a>(
            &'a self,
            _: &'a RepoSlug,
            _: &'a str,
        ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
            Box::pin(async {
                Err(GitHubError::RateLimited {
                    bucket: RateLimitBucket::Core,
                    priority: Priority::Background,
                    retry_at: DateTime::from_timestamp(START + 100, 0).unwrap(),
                    reason: RateLimitReason::PrimaryExhausted,
                }
                .into())
            })
        }

        fn fetch_issues_delta<'a>(
            &'a self,
            slug: &'a RepoSlug,
            since: Option<i64>,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
            InertDeltaClient.fetch_issues_delta(slug, since, etag)
        }

        fn fetch_pulls_delta<'a>(
            &'a self,
            slug: &'a RepoSlug,
            state: &'a str,
            since: Option<i64>,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
            InertDeltaClient.fetch_pulls_delta(slug, state, since, etag)
        }

        fn fetch_issue_relations<'a>(
            &'a self,
            slug: &'a RepoSlug,
            issues: &'a [u64],
        ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
            InertDeltaClient.fetch_issue_relations(slug, issues)
        }
    }

    #[tokio::test]
    async fn an_exhausted_quota_pauses_other_repositories_before_the_failed_sync_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let client = Arc::new(LimitedClient {
            github: foreman_github::GitHubClient::builder().build().unwrap(),
            reporting: Notify::new(),
        });
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_delta_client(client.clone())
            .start()
            .await
            .unwrap();
        let (ctx, syncer) = (
            daemon.sync_context().unwrap(),
            daemon.delta_syncer().unwrap(),
        );
        ctx.core
            .store
            .upsert_repo(repo("acme/limited"))
            .await
            .unwrap();
        let time = HostTime::new();
        let coordinator = CatchupCoordinator::new(time.clone(), 60);
        let mut syncs = RunningSyncs::new(&coordinator, ctx);
        coordinator.queue_boot(BTreeSet::from(["acme/other".to_owned()]));

        let alerts = ctx.core.watch_reconcile_lock(GLOBAL_EVENT_REPO);
        let held = alerts.lock().await;
        {
            let mut limited = pin!(syncer.sync_repo(ctx, "acme/limited"));
            tokio::select! {
                _ = &mut limited => panic!("the sync ended while its alerts were held up"),
                () = client.reporting.notified() => {}
            }
            syncs.start_queued(syncer);
            assert!(syncs.tasks.is_empty());
        }
        syncs.start_queued(syncer);
        assert!(
            syncs.tasks.is_empty(),
            "cancelling the sync keeps the pause"
        );
        drop(held);
        time.wall.advance(100);
        syncs.start_queued(syncer);
        assert_eq!(syncs.tasks.len(), 1);
        drop(syncs);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dropped_syncs_free_their_repositories_and_owe_a_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .start()
            .await
            .unwrap();
        let ctx = daemon.sync_context().unwrap();
        let coordinator = CatchupCoordinator::new(HostTime::new(), 60);
        let start = || {
            coordinator.queue_boot(BTreeSet::from(["acme/app".to_owned()]));
            coordinator.state().next_start(|_| true)
        };
        let mut syncs = RunningSyncs::new(&coordinator, ctx);
        syncs.start(start().unwrap(), std::future::pending());
        assert_eq!(start(), None);
        drop(syncs);
        assert!(ctx.recovery.retry_times().contains_key("acme/app"));
        assert!(start().is_some());
        daemon.shutdown().await.unwrap();
    }
}
