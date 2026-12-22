use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use foreman_runtime::BoxFuture;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};
use tracing::{info, warn};

use super::runtime::until_shutdown;
use crate::core::wakes::{Wake, WakeCause, WakeKey, WakeRun};
use crate::core::{DaemonCore, Wakes};
use crate::error::{ForemandError, ForemandResult};
use crate::peer::Clock;
use crate::sync::SyncContext;

const MAX_VISUAL_QA_RUNS: usize = 4;
const RUN_LIMIT: Duration = Duration::from_secs(5 * 60);
const MIN_SPACING: Duration = Duration::from_secs(1);
/// Tokio timers stop while the host sleeps, so the wall clock is read again at least this often.
const MAX_PARK: Duration = Duration::from_secs(15);

type RunResult = ForemandResult<WakeRun>;
type Handler = dyn Fn(WakeKey) -> BoxFuture<'static, RunResult> + Send + Sync;

pub(super) struct ReconcilerTask {
    task: JoinHandle<()>,
    requests: mpsc::Sender<oneshot::Sender<()>>,
}

impl ReconcilerTask {
    pub(super) fn spawn(ctx: Arc<SyncContext>, stop: watch::Receiver<bool>) -> Self {
        let core = Arc::clone(&ctx.core);
        Self::with_handler(
            Arc::clone(&core.wakes),
            Arc::clone(&core.clock),
            wake_synced_repos(Arc::clone(&core)),
            Box::new(move |key| Box::pin(Arc::clone(&ctx).run_wake(key))),
            (stop, core.config.default_stop_grace),
        )
    }

    fn with_handler(
        wakes: Arc<Wakes>,
        clock: Arc<dyn Clock>,
        boot: impl Future<Output = ()> + Send + 'static,
        handler: Box<Handler>,
        (stop, grace): (watch::Receiver<bool>, Duration),
    ) -> Self {
        let (requests, due_requests) = mpsc::channel(1);
        let reconciler = Reconciler {
            wakes,
            clock,
            handler,
            requests: due_requests,
            waiting: Vec::new(),
            runs: JoinSet::new(),
            running: HashMap::new(),
            started: HashMap::new(),
            follow_ups: JoinSet::new(),
        };
        Self {
            task: tokio::spawn(reconciler.drive(boot, stop, grace)),
            requests,
        }
    }

    /// Runs everything due and waits for it, or returns at once when the driver has stopped.
    pub(super) async fn run_due(&self) {
        let (done, idle) = oneshot::channel();
        if self.requests.send(done).await.is_ok() {
            let _ = idle.await;
        }
    }

    /// Waits for the driver, which ends within the stop grace once stop is signalled.
    pub(super) async fn stopped(self) {
        if let Err(error) = self.task.await {
            warn!(%error, "wake reconciler ended unexpectedly");
        }
    }

    pub(super) fn abort(&self) {
        self.task.abort();
    }
}

async fn wake_synced_repos(core: Arc<DaemonCore>) {
    let repos = match core.store.list_repos().await {
        Ok(repos) => repos,
        Err(error) => {
            warn!(%error, "could not schedule alerts for synced repositories");
            return;
        }
    };
    let wake = Wake {
        at: core.clock.now_unix(),
        cause: WakeCause::Boot,
    };
    for record in repos.into_iter().filter(|repo| repo.last_sync_at.is_some()) {
        let key = WakeKey::Watch { repo: record.repo };
        core.wakes.raise(&key, wake);
    }
}

struct Reconciler {
    wakes: Arc<Wakes>,
    clock: Arc<dyn Clock>,
    handler: Box<Handler>,
    requests: mpsc::Receiver<oneshot::Sender<()>>,
    waiting: Vec<oneshot::Sender<()>>,
    runs: JoinSet<RunResult>,
    running: HashMap<Id, (WakeKey, Wake)>,
    started: HashMap<WakeKey, Instant>,
    follow_ups: JoinSet<()>,
}

impl Reconciler {
    async fn drive(
        mut self,
        boot: impl Future<Output = ()>,
        mut stop: watch::Receiver<bool>,
        grace: Duration,
    ) {
        until_shutdown(&mut stop, boot).await;
        while !*stop.borrow() {
            self.start_due();
            self.answer_when_idle();
            let park = self.park();
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => break,
                Some(ended) = self.runs.join_next_with_id() => self.settle(ended),
                Some(ended) = self.follow_ups.join_next() => report_follow_up(ended),
                Some(done) = self.requests.recv() => {
                    self.started.clear();
                    self.waiting.push(done);
                }
                () = self.wakes.moved() => {}
                () = sleep(park) => {}
            }
        }
        self.drain(grace).await;
    }

    fn start_due(&mut self) {
        let tick = Instant::now();
        self.started
            .retain(|_, at| tick.duration_since(*at) < MIN_SPACING);
        let free = self.free_visual_qa_runs();
        let due = self
            .wakes
            .schedule()
            .start_due(self.clock.now_unix(), free, |key| {
                self.started.contains_key(key)
            });
        for (key, wake) in due {
            info!(%key, cause = ?wake.cause, due = wake.at, "wake run");
            let run = (self.handler)(key.clone());
            let task = self.runs.spawn(async move {
                timeout(RUN_LIMIT, run).await.unwrap_or_else(|_| {
                    Err(ForemandError::TaskJoin(format!(
                        "wake run exceeded {} seconds",
                        RUN_LIMIT.as_secs()
                    )))
                })
            });
            self.started.insert(key.clone(), tick);
            self.running.insert(task.id(), (key, wake));
        }
    }

    fn free_visual_qa_runs(&self) -> usize {
        let running = self.running.values().filter(|(key, _)| key.is_visual_qa());
        MAX_VISUAL_QA_RUNS.saturating_sub(running.count())
    }

    fn answer_when_idle(&mut self) {
        if self.waiting.is_empty() || !self.runs.is_empty() || !self.follow_ups.is_empty() {
            return;
        }
        let now = self.clock.now_unix();
        if self.wakes.schedule().waiting().any(|(_, at)| at <= now) {
            return;
        }
        for done in self.waiting.drain(..) {
            let _ = done.send(());
        }
    }

    fn park(&self) -> Duration {
        let visual_qa_full = self.free_visual_qa_runs() == 0;
        let now = self.clock.now_utc().timestamp_millis();
        let tick = Instant::now();
        self.wakes
            .schedule()
            .waiting()
            .filter(|(key, _)| !(visual_qa_full && key.is_visual_qa()))
            .map(|(key, at)| {
                let due = at.saturating_mul(1_000).saturating_sub(now);
                let due = Duration::from_millis(u64::try_from(due).unwrap_or(0));
                let spacing = self.started.get(key).map_or(Duration::ZERO, |started| {
                    (*started + MIN_SPACING).saturating_duration_since(tick)
                });
                due.max(spacing)
            })
            .min()
            .map_or(MAX_PARK, |due| due.min(MAX_PARK))
    }

    fn settle(&mut self, ended: Result<(Id, RunResult), JoinError>) {
        let (id, result) = ended.unwrap_or_else(|error| {
            (
                error.id(),
                Err(ForemandError::TaskJoin(format!("wake run: {error}"))),
            )
        });
        let Some((key, wake)) = self.running.remove(&id) else {
            return;
        };
        match result {
            Ok(run) => self.succeeded(&key, run),
            Err(error) => self.failed(&key, &error),
        }
        let next = self.wakes.schedule().settle(&key);
        info!(
            %key, cause = ?wake.cause, due = wake.at,
            next_due = next.map(|next| next.at), "wake settled"
        );
    }

    fn succeeded(&mut self, key: &WakeKey, WakeRun { next, follow_up }: WakeRun) {
        self.wakes.recovered(key);
        if let Some(at) = next {
            let cause = WakeCause::DeadlineStands;
            self.wakes.raise(key, Wake { at, cause });
        }
        if let Some(follow_up) = follow_up {
            self.follow_ups.spawn(follow_up);
        }
    }

    fn failed(&self, key: &WakeKey, error: &ForemandError) {
        warn!(%key, %error, "wake run failed");
        let now = self.clock.now_unix();
        self.wakes.raise_after_failure(key, now, error);
    }

    async fn drain(&mut self, grace: Duration) {
        let drained = timeout(grace, async {
            loop {
                tokio::select! {
                    Some(ended) = self.runs.join_next_with_id() => self.settle(ended),
                    Some(ended) = self.follow_ups.join_next() => report_follow_up(ended),
                    else => break,
                }
            }
        });
        if drained.await.is_err() {
            warn!("wake runs exceeded the shutdown grace period; aborting");
            self.runs.shutdown().await;
            self.follow_ups.shutdown().await;
        }
    }
}

fn report_follow_up(ended: Result<(), JoinError>) {
    if let Err(error) = ended {
        warn!(%error, "wake follow-up failed");
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst};

    use foreman_github::{GitHubError, RateLimitBucket};
    use tokio::sync::Semaphore;

    use super::*;

    const NOW: i64 = 1_000;
    const GRACE: Duration = Duration::from_secs(30);

    struct PausedClock {
        start: Instant,
        step: AtomicI64,
    }

    impl PausedClock {
        fn now_millis(&self) -> i64 {
            (NOW + self.step.load(SeqCst)) * 1_000 + self.start.elapsed().as_millis() as i64
        }

        fn elapsed(&self) -> u64 {
            self.start.elapsed().as_secs()
        }
    }

    impl Clock for PausedClock {
        fn now_unix(&self) -> i64 {
            self.now_millis().div_euclid(1_000)
        }

        fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
            chrono::DateTime::from_timestamp_millis(self.now_millis()).unwrap()
        }
    }

    struct Rig {
        wakes: Arc<Wakes>,
        clock: Arc<PausedClock>,
        starts: Arc<Mutex<Vec<u64>>>,
        stop: watch::Sender<bool>,
        task: ReconcilerTask,
    }

    impl Rig {
        fn start(
            run: impl Fn(usize) -> BoxFuture<'static, RunResult> + Send + Sync + 'static,
        ) -> Self {
            let wakes = Arc::<Wakes>::default();
            let clock = Arc::new(PausedClock {
                start: Instant::now(),
                step: AtomicI64::new(0),
            });
            let starts = Arc::<Mutex<Vec<u64>>>::default();
            let (stop, stopping) = watch::channel(false);
            let handler: Box<Handler> = Box::new({
                let (clock, starts) = (clock.clone(), starts.clone());
                move |_| {
                    let mut starts = starts.lock().unwrap();
                    starts.push(clock.elapsed());
                    run(starts.len())
                }
            });
            let task = ReconcilerTask::with_handler(
                wakes.clone(),
                clock.clone(),
                ready(()),
                handler,
                (stopping, GRACE),
            );
            Self {
                wakes,
                clock,
                starts,
                stop,
                task,
            }
        }

        fn wake(&self, pr: u64, at: i64) {
            let cause = WakeCause::AssessmentFailed;
            self.wakes.raise(&key(pr), Wake { at, cause });
        }

        fn starts(&self) -> Vec<u64> {
            self.starts.lock().unwrap().clone()
        }
    }

    fn key(pr: u64) -> WakeKey {
        WakeKey::VisualQaAttempt {
            repo: "acme/app".into(),
            pr,
        }
    }

    fn settled() -> RunResult {
        Ok(WakeRun::default())
    }

    fn failed() -> RunResult {
        Err(ForemandError::Plan("sidecar unavailable".into()))
    }

    fn deadline_reached_during_the_run() -> RunResult {
        Ok(WakeRun {
            next: Some(NOW),
            follow_up: None,
        })
    }

    fn deadline_stands() -> RunResult {
        Ok(WakeRun {
            next: Some(NOW + 60),
            follow_up: None,
        })
    }

    fn quota_exhausted() -> RunResult {
        let retry_at = chrono::DateTime::from_timestamp_millis((NOW + 89) * 1_000 + 1);
        Err(ForemandError::GitHub(GitHubError::SecondaryRateLimited {
            bucket: RateLimitBucket::Core,
            retry_after: Duration::from_secs(90),
            retry_at: retry_at.unwrap(),
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn every_way_a_run_ends_leads_to_the_next_due_run() {
        type FirstRun = fn() -> BoxFuture<'static, RunResult>;
        let cases: [(&str, FirstRun, &[u64]); 6] = [
            (
                "reached",
                || Box::pin(async { deadline_reached_during_the_run() }),
                &[0, 1],
            ),
            (
                "deadline",
                || Box::pin(async { deadline_stands() }),
                &[0, 60],
            ),
            ("error", || Box::pin(async { failed() }), &[0, 15]),
            ("quota", || Box::pin(async { quota_exhausted() }), &[0, 90]),
            (
                "panic",
                || Box::pin(async { panic!("run panicked") }),
                &[0, 15],
            ),
            ("hang", || Box::pin(pending()), &[0, 315]),
        ];
        for (name, first, expected) in cases {
            let rig = Rig::start(move |run| {
                if run == 1 {
                    first()
                } else {
                    Box::pin(async { settled() })
                }
            });
            rig.wake(1, NOW);
            sleep(Duration::from_secs(1_000)).await;
            assert_eq!(rig.starts(), expected, "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_failures_back_off_to_five_minutes_until_a_run_succeeds() {
        let rig =
            Rig::start(|run| Box::pin(async move { if run < 8 { failed() } else { settled() } }));
        rig.wake(1, NOW);
        sleep(Duration::from_secs(2_000)).await;
        assert_eq!(rig.starts(), [0, 15, 45, 105, 225, 465, 765, 1_065]);

        rig.wakes.raise_after_failure(
            &key(1),
            rig.clock.now_unix(),
            &ForemandError::Plan("late".into()),
        );
        sleep(Duration::from_secs(100)).await;
        assert_eq!(rig.starts().last(), Some(&2_015));
    }

    #[tokio::test(start_paused = true)]
    async fn clock_steps_neither_hold_a_key_back_nor_hide_a_deadline() {
        let rig = Rig::start(|_| Box::pin(async { settled() }));
        rig.wake(1, NOW);
        sleep(Duration::from_millis(10)).await;
        rig.clock.step.store(-3_600, SeqCst);
        for _ in 0..3 {
            rig.wake(1, rig.clock.now_unix());
        }
        sleep(Duration::from_secs(9)).await;
        assert_eq!(rig.starts(), [0, 1]);

        rig.wake(1, rig.clock.now_unix() + 7_200);
        sleep(Duration::from_secs(1)).await;
        let woke = rig.clock.elapsed();
        rig.clock.step.store(3_600, SeqCst);
        sleep(Duration::from_secs(60)).await;
        let starts = rig.starts();
        assert_eq!(starts.len(), 3);
        assert!((woke..=woke + 15).contains(&starts[2]), "{starts:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_starts_as_its_due_second_begins() {
        let rig = Rig::start(|_| Box::pin(async { settled() }));
        sleep(Duration::from_millis(900)).await;
        rig.wake(1, NOW + 2);
        sleep(Duration::from_millis(1_110)).await;
        assert_eq!(rig.starts(), [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_four_visual_qa_runs_start_and_never_delay_a_watch() {
        let gate = Arc::new(Semaphore::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let rig = Rig::start({
            let (gate, active) = (gate.clone(), active.clone());
            move |_| {
                let (gate, active) = (gate.clone(), active.clone());
                Box::pin(async move {
                    active.fetch_add(1, SeqCst);
                    gate.acquire().await.unwrap().forget();
                    active.fetch_sub(1, SeqCst);
                    settled()
                })
            }
        });
        for pr in 1..=6 {
            rig.wake(pr, NOW);
        }
        sleep(Duration::from_secs(30)).await;
        assert_eq!(active.load(SeqCst), 4);
        let watch = WakeKey::Watch {
            repo: "acme/app".into(),
        };
        let cause = WakeCause::ThresholdAhead;
        rig.wakes.raise(
            &watch,
            Wake {
                at: NOW + 37,
                cause,
            },
        );
        sleep(Duration::from_secs(10)).await;
        assert_eq!(rig.starts(), [0, 0, 0, 0, 37]);
        gate.add_permits(1);
        sleep(Duration::from_secs(1)).await;
        assert_eq!((active.load(SeqCst), rig.starts().len()), (5, 6));
        gate.add_permits(6);
        rig.task.run_due().await;
        assert_eq!((active.load(SeqCst), rig.starts().len()), (0, 7));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_finishes_started_work_and_starts_nothing_new() {
        let armed = Arc::new(AtomicUsize::new(0));
        let rig = Rig::start({
            let armed = armed.clone();
            move |_| {
                let armed = armed.clone();
                Box::pin(async move {
                    sleep(Duration::from_secs(5)).await;
                    let follow_up: BoxFuture<'static, ()> = Box::pin(async move {
                        sleep(Duration::from_secs(10)).await;
                        armed.fetch_add(1, SeqCst);
                    });
                    Ok(WakeRun {
                        next: Some(NOW + 6),
                        follow_up: Some(follow_up),
                    })
                })
            }
        });
        rig.wake(1, NOW);
        rig.wake(2, NOW + 3);
        sleep(Duration::from_secs(1)).await;
        rig.stop.send(true).unwrap();
        rig.task.stopped().await;
        assert_eq!(rig.starts.lock().unwrap().as_slice(), [0]);
        assert_eq!((armed.load(SeqCst), rig.clock.elapsed()), (1, 15));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_aborts_what_outlasts_the_grace() {
        let rig = Rig::start(|run| {
            Box::pin(async move {
                if run == 1 {
                    pending::<()>().await;
                }
                Ok(WakeRun {
                    next: None,
                    follow_up: Some(Box::pin(pending())),
                })
            })
        });
        rig.wake(1, NOW);
        rig.wake(2, NOW);
        sleep(Duration::from_secs(1)).await;
        rig.stop.send(true).unwrap();
        rig.task.stopped().await;
        assert_eq!(rig.clock.elapsed(), 1 + GRACE.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_follow_up_outlives_the_run_time_limit() {
        let armed = Arc::new(AtomicUsize::new(0));
        let rig = Rig::start({
            let armed = armed.clone();
            move |_| {
                let armed = armed.clone();
                let follow_up: BoxFuture<'static, ()> = Box::pin(async move {
                    sleep(RUN_LIMIT * 2).await;
                    armed.fetch_add(1, SeqCst);
                });
                Box::pin(async move {
                    Ok(WakeRun {
                        next: None,
                        follow_up: Some(follow_up),
                    })
                })
            }
        });
        rig.wake(1, NOW);
        rig.task.run_due().await;
        assert_eq!(armed.load(SeqCst), 1);
    }
}
