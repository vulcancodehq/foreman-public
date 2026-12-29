use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use chrono::Utc;

use crate::config::DEFAULT_SYNC_TICK_SECS;
use crate::core::wakes::RetryBackoff;

pub const DEFAULT_WALL_JUMP_THRESHOLD_SECS: i64 = 15;

const MAX_STALENESS_SECS: i64 = 600;
/// Waiting for one more tick after this could pass [`MAX_STALENESS_SECS`].
const STALE_AFTER_SECS: i64 = MAX_STALENESS_SECS - DEFAULT_SYNC_TICK_SECS as i64;

/// Injectable monotonic + wall-clock source for deterministic sleep-wake testing without sleeps.
pub trait TimeSource: Send + Sync {
    fn monotonic_secs(&self) -> u64;
    fn wall_unix(&self) -> i64;
}

/// Production [`TimeSource`] backed by `Instant::now()` and `Utc::now()`.
#[derive(Debug)]
pub struct SystemTimeSource {
    epoch: Instant,
}

impl Default for SystemTimeSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemTimeSource {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl TimeSource for SystemTimeSource {
    fn monotonic_secs(&self) -> u64 {
        self.epoch.elapsed().as_secs()
    }
    fn wall_unix(&self) -> i64 {
        Utc::now().timestamp()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchupReason {
    WallClockJump {
        drift_secs: i64,
    },
    WebhookSilence {
        silent_secs: i64,
    },
    NeverSynced,
    /// Webhooks kept postponing the sync.
    Stale {
        elapsed_secs: i64,
    },
    /// A sync or delivery failed or was cut short.
    RecoveryOwed,
}

/// Wall-clock times that decide whether a repository is due for a sync.
#[derive(Clone, Copy, Default)]
pub(crate) struct RepoActivity {
    pub(crate) webhook: Option<i64>,
    pub(crate) sync_started: Option<i64>,
    pub(crate) sync_finished: Option<i64>,
    pub(crate) retry_at: Option<i64>,
}

/// Detects host sleep/wake jumps and per-repository webhook silence using injectable clocks.
pub struct SleepWakeDetector {
    time: Arc<dyn TimeSource>,
    last_monotonic_secs: u64,
    last_wall_unix: i64,
    wall_jump_threshold_secs: i64,
    catchup_silence_secs: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct SleepWakeSample {
    monotonic_secs: u64,
    pub(crate) wall_unix: i64,
    jump: Option<CatchupReason>,
}

impl SleepWakeDetector {
    pub fn new(time: Arc<dyn TimeSource>, catchup_silence_secs: u64) -> Self {
        let (last_monotonic_secs, last_wall_unix) = (time.monotonic_secs(), time.wall_unix());
        Self {
            time,
            last_monotonic_secs,
            last_wall_unix,
            wall_jump_threshold_secs: DEFAULT_WALL_JUMP_THRESHOLD_SECS,
            catchup_silence_secs: i64::try_from(catchup_silence_secs).unwrap_or(i64::MAX),
        }
    }

    pub fn with_wall_jump_threshold(mut self, threshold_secs: i64) -> Self {
        self.wall_jump_threshold_secs = threshold_secs.max(1);
        self
    }

    pub fn wall_unix(&self) -> i64 {
        self.time.wall_unix()
    }

    pub(crate) fn sample(&self) -> SleepWakeSample {
        let monotonic_secs = self.time.monotonic_secs();
        let wall_unix = self.time.wall_unix();
        let mono_delta = i64::try_from(monotonic_secs.saturating_sub(self.last_monotonic_secs))
            .unwrap_or(i64::MAX);
        let drift_secs = wall_unix
            .saturating_sub(self.last_wall_unix)
            .saturating_sub(mono_delta);
        let jump = (drift_secs >= self.wall_jump_threshold_secs)
            .then_some(CatchupReason::WallClockJump { drift_secs });
        SleepWakeSample {
            monotonic_secs,
            wall_unix,
            jump,
        }
    }

    pub(crate) fn advance(&mut self, sample: SleepWakeSample) {
        self.last_monotonic_secs = sample.monotonic_secs;
        self.last_wall_unix = sample.wall_unix;
    }

    fn silence_reason(&self, wall_now: i64, last_activity: Option<i64>) -> Option<CatchupReason> {
        match last_activity {
            None => Some(CatchupReason::NeverSynced),
            Some(ts) if wall_now < ts => Some(CatchupReason::WebhookSilence { silent_secs: 0 }),
            Some(ts) => {
                let silent_secs = wall_now.saturating_sub(ts);
                (silent_secs >= self.catchup_silence_secs)
                    .then_some(CatchupReason::WebhookSilence { silent_secs })
            }
        }
    }

    fn trigger_for_sample(
        &self,
        sample: SleepWakeSample,
        last_activity: Option<i64>,
    ) -> Option<CatchupReason> {
        sample
            .jump
            .or_else(|| self.silence_reason(sample.wall_unix, last_activity))
    }

    pub fn check_trigger(&mut self, last_activity_unix: Option<i64>) -> Option<CatchupReason> {
        let sample = self.sample();
        let reason = self.trigger_for_sample(sample, last_activity_unix);
        self.advance(sample);
        reason
    }

    /// Evaluates one repository without advancing the sleep-wake baseline.
    pub(crate) fn due(
        &self,
        sample: SleepWakeSample,
        activity: RepoActivity,
    ) -> Option<CatchupReason> {
        let now = sample.wall_unix;
        let Some(started) = activity.sync_started else {
            return Some(CatchupReason::NeverSynced);
        };
        let elapsed_secs = now.saturating_sub(started);
        sample
            .jump
            .or_else(|| {
                activity
                    .retry_at
                    .is_some_and(|at| at <= now)
                    .then_some(CatchupReason::RecoveryOwed)
            })
            .or_else(|| {
                (!(0..STALE_AFTER_SECS).contains(&elapsed_secs))
                    .then_some(CatchupReason::Stale { elapsed_secs })
            })
            .or_else(|| {
                self.silence_reason(
                    now,
                    activity
                        .webhook
                        .max(activity.sync_finished)
                        .or(Some(started)),
                )
            })
    }
}

/// When background catch-up may next spend GitHub quota. Every repository shares it, because
/// repositories of one installation or token share its quota.
#[derive(Default)]
pub(crate) struct QuotaPause(AtomicI64);

impl QuotaPause {
    /// An earlier deadline never shortens a pause.
    pub(crate) fn extend(&self, until: i64) {
        self.0.fetch_max(until, Ordering::AcqRel);
    }

    /// Retires a deadline that has passed, so that a clock set back cannot revive it.
    pub(crate) fn covers(&self, now: i64) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |until| {
                (until <= now).then_some(0)
            })
            .is_err()
    }
}

/// Tracks which repositories owe a full sync: each one until its first complete sync since the
/// daemon started, and again after every failure.
#[derive(Default)]
pub(crate) struct RecoveryLedger(Mutex<HashMap<String, Recovery>>);

#[derive(Default)]
struct Recovery {
    failures: u64,
    settled: bool,
    retry: Option<RetryBackoff>,
}

/// The failures known when a sync started. The sync can settle no later one.
#[derive(Clone, Copy)]
pub(crate) struct RecoveryAttempt {
    failures: u64,
    pub(crate) owed: bool,
}

impl RecoveryLedger {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Recovery>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a failure. A retry already waiting keeps its time, so failures cannot postpone it.
    pub(crate) fn owe(&self, repo: &str, now: i64) {
        let mut repos = self.lock();
        let recovery = repos.entry(repo.to_owned()).or_default();
        recovery.failures += 1;
        recovery.settled = false;
        recovery.retry.get_or_insert_with(|| {
            let mut retry = RetryBackoff::default();
            retry.defer(now);
            retry
        });
    }

    /// Call before the sync reads anything. Schedules the next retry in case this one falls short.
    pub(crate) fn begin(&self, repo: &str, now: i64) -> RecoveryAttempt {
        let mut repos = self.lock();
        let recovery = repos.entry(repo.to_owned()).or_default();
        if let Some(retry) = &mut recovery.retry {
            retry.defer(now);
        }
        RecoveryAttempt {
            failures: recovery.failures,
            owed: !std::mem::take(&mut recovery.settled),
        }
    }

    /// Settles what `attempt` set out to recover, unless something has failed since it began.
    pub(crate) fn settle(&self, repo: &str, attempt: RecoveryAttempt) {
        if let Some(recovery) = self.lock().get_mut(repo)
            && recovery.failures == attempt.failures
        {
            recovery.settled = true;
            recovery.retry = None;
        }
    }

    pub(crate) fn retry_times(&self) -> HashMap<String, i64> {
        self.lock()
            .iter()
            .filter_map(|(repo, recovery)| Some((repo.clone(), recovery.retry?.at)))
            .collect()
    }
}
