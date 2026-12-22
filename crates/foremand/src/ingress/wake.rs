use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;

pub const DEFAULT_WALL_JUMP_THRESHOLD_SECS: i64 = 15;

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
    WallClockJump { drift_secs: i64 },
    WebhookSilence { silent_secs: i64 },
    NeverSynced,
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

    /// Evaluates catch-up obligations independently per registered repository.
    pub fn check_repos(
        &mut self,
        repo_watermarks: &[(String, Option<i64>)],
    ) -> Vec<(String, CatchupReason)> {
        let sample = self.sample();
        let due = self.preview_repos(
            sample,
            repo_watermarks
                .iter()
                .map(|(repo, activity)| (repo.as_str(), *activity)),
        );
        self.advance(sample);
        due
    }

    pub(crate) fn preview_repos<'a>(
        &self,
        sample: SleepWakeSample,
        repo_watermarks: impl IntoIterator<Item = (&'a str, Option<i64>)>,
    ) -> Vec<(String, CatchupReason)> {
        repo_watermarks
            .into_iter()
            .filter_map(|(repo, activity)| {
                self.trigger_for_sample(sample, activity)
                    .map(|reason| (repo.to_owned(), reason))
            })
            .collect()
    }
}
