use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;

use foreman_runtime::BoxFuture;
use serde::{Deserialize, Serialize};

pub(crate) const MIN_RETRY_SECS: i64 = 15;
const MAX_DEFER_SECS: i64 = 300;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct RetryBackoff {
    #[serde(default)]
    deferrals: u8,
    pub(crate) at: i64,
}

impl RetryBackoff {
    pub(crate) const fn first_at(at: i64) -> Self {
        Self { deferrals: 0, at }
    }

    pub(crate) fn defer(&mut self, now: i64) -> i64 {
        let delay = (MIN_RETRY_SECS << self.deferrals.min(5)).min(MAX_DEFER_SECS);
        self.deferrals = self.deferrals.saturating_add(1);
        self.at = now.saturating_add(delay);
        self.at
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum WakeKey {
    /// Reruns a pass that failed or whose authority changed, for whatever revision is live by then.
    VisualQaPass { repo: String, pr: u64 },
    /// Retries a failed assessment of the same head, base and policy.
    VisualQaAttempt { repo: String, pr: u64 },
    /// Looks up or assesses one default-branch commit again, whatever the branch's head is by then.
    DefaultQa { repo: String, sha: String },
    /// Projects a repository's alerts and readiness again.
    Watch { repo: String },
}

impl WakeKey {
    pub(crate) const fn is_visual_qa(&self) -> bool {
        matches!(
            self,
            Self::VisualQaPass { .. } | Self::VisualQaAttempt { .. } | Self::DefaultQa { .. }
        )
    }
}

impl fmt::Display for WakeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VisualQaPass { repo, pr } => write!(f, "visual_qa_pass:{repo}#{pr}"),
            Self::VisualQaAttempt { repo, pr } => write!(f, "visual_qa_attempt:{repo}#{pr}"),
            Self::DefaultQa { repo, sha } => write!(f, "default_qa:{repo}@{sha}"),
            Self::Watch { repo } => write!(f, "watch:{repo}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WakeCause {
    AssessmentFailed,
    AssessmentRefused,
    PassFailed,
    DeadlineStands,
    Boot,
    ThresholdAhead,
    LaneChanged,
    FounderCommand,
    AuthorityChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wake {
    pub(crate) at: i64,
    pub(crate) cause: WakeCause,
}

#[derive(Default)]
pub(crate) struct WakeRun {
    /// A deadline that was still ahead when the run checked it. Returning one that had already
    /// passed by then would run the key every second.
    pub(crate) next: Option<i64>,
    /// Work that the run's time limit must not cut short.
    pub(crate) follow_up: Option<BoxFuture<'static, ()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Waiting(Wake),
    Running { again: Option<Wake> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Raised {
    Scheduled,
    Replaced(Wake),
    Kept,
}

/// Earliest due time per key, with at most one run per key.
#[derive(Clone, Default)]
pub(crate) struct Schedule {
    slots: BTreeMap<WakeKey, Slot>,
    backoffs: BTreeMap<WakeKey, RetryBackoff>,
}

impl Schedule {
    /// An earlier wake replaces a later one. A wake during a run causes one more run.
    pub(crate) fn raise(&mut self, key: &WakeKey, wake: Wake) -> Raised {
        let known = match self.slots.entry(key.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(Slot::Waiting(wake));
                return Raised::Scheduled;
            }
            Entry::Occupied(slot) => match slot.into_mut() {
                Slot::Waiting(known) => known,
                Slot::Running { again: Some(known) } => known,
                Slot::Running { again } => {
                    *again = Some(wake);
                    return Raised::Scheduled;
                }
            },
        };
        if wake.at < known.at {
            Raised::Replaced(std::mem::replace(known, wake))
        } else {
            Raised::Kept
        }
    }

    /// Starts due keys, longest due first, skipping those the caller holds back. At most
    /// `visual_qa_limit` of them are Visual QA keys.
    pub(crate) fn start_due(
        &mut self,
        now: i64,
        mut visual_qa_limit: usize,
        held: impl Fn(&WakeKey) -> bool,
    ) -> Vec<(WakeKey, Wake)> {
        let mut due: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(key, slot)| match slot {
                Slot::Waiting(wake) if wake.at <= now && !held(key) => Some((key.clone(), *wake)),
                _ => None,
            })
            .collect();
        due.sort_by_key(|(_, wake)| wake.at);
        due.retain(|(key, _)| {
            if !key.is_visual_qa() {
                return true;
            }
            let free = visual_qa_limit > 0;
            visual_qa_limit = visual_qa_limit.saturating_sub(1);
            free
        });
        for (key, _) in &due {
            self.slots
                .insert(key.clone(), Slot::Running { again: None });
        }
        due
    }

    /// Frees a key whose run ended and returns the wake it waits for next.
    pub(crate) fn settle(&mut self, key: &WakeKey) -> Option<Wake> {
        let Some(&Slot::Running { again }) = self.slots.get(key) else {
            return None;
        };
        match again {
            Some(wake) => self.slots.insert(key.clone(), Slot::Waiting(wake)),
            None => self.slots.remove(key),
        };
        again
    }

    pub(crate) fn waiting(&self) -> impl Iterator<Item = (&WakeKey, i64)> {
        self.slots.iter().filter_map(|(key, slot)| match slot {
            Slot::Waiting(wake) => Some((key, wake.at)),
            Slot::Running { .. } => None,
        })
    }

    pub(crate) fn back_off(&mut self, key: &WakeKey, now: i64) -> i64 {
        self.backoffs.entry(key.clone()).or_default().defer(now)
    }

    pub(crate) fn recovered(&mut self, key: &WakeKey) {
        self.backoffs.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(pr: u64) -> WakeKey {
        WakeKey::VisualQaAttempt {
            repo: "acme/app".into(),
            pr,
        }
    }

    fn wake(at: i64) -> Wake {
        Wake {
            at,
            cause: WakeCause::AssessmentFailed,
        }
    }

    #[derive(Clone, Copy, Default)]
    struct Expected {
        running: bool,
        owed: Option<i64>,
    }

    impl Expected {
        fn owe(&mut self, at: i64) {
            self.owed = Some(self.owed.map_or(at, |known| known.min(at)));
        }
    }

    fn explore(schedule: &Schedule, expected: [Expected; 2], now: i64, depth: u32) {
        for (pr, want) in (0..).zip(expected) {
            let owed = match schedule.slots.get(&key(pr)) {
                None => (false, None),
                Some(Slot::Waiting(wake)) => (false, Some(wake.at)),
                Some(Slot::Running { again }) => (true, again.map(|wake| wake.at)),
            };
            assert_eq!(owed, (want.running, want.owed), "key {pr} at {now}");
        }
        if depth == 0 {
            return;
        }
        for pr in 0..2_usize {
            let target = key(pr as u64);
            for at in [now, now + 2] {
                let (mut schedule, mut expected) = (schedule.clone(), expected);
                schedule.raise(&target, wake(at));
                expected[pr].owe(at);
                explore(&schedule, expected, now, depth - 1);
            }
            if expected[pr].running {
                let (mut schedule, mut expected) = (schedule.clone(), expected);
                let next = schedule.settle(&target).map(|wake| wake.at);
                expected[pr].running = false;
                assert_eq!(next, expected[pr].owed);
                explore(&schedule, expected, now, depth - 1);
            }
        }
        let (mut started, mut after) = (schedule.clone(), expected);
        let due = started.start_due(now, 2, |_| false);
        for (pr, want) in (0..).zip(&mut after) {
            let starts = !want.running && want.owed.is_some_and(|at| at <= now);
            assert_eq!(due.iter().any(|(started, _)| *started == key(pr)), starts);
            if starts {
                *want = Expected {
                    running: true,
                    owed: None,
                };
            }
        }
        explore(&started, after, now, depth - 1);
        explore(schedule, expected, now + 1, depth - 1);
    }

    #[test]
    fn every_interleaving_keeps_the_earliest_wake_and_one_run_per_key() {
        explore(&Schedule::default(), [Expected::default(); 2], 0, 6);
    }

    #[test]
    fn the_longest_due_keys_start_first_within_the_visual_qa_limit() {
        let mut schedule = Schedule::default();
        for (pr, at) in [(1, 30), (2, 10), (3, 20), (4, 5), (5, 99)] {
            schedule.raise(&key(pr), wake(at));
        }
        let watch = WakeKey::Watch {
            repo: "acme/app".into(),
        };
        schedule.raise(&watch, wake(40));
        let started = |schedule: &mut Schedule| {
            schedule
                .start_due(50, 2, |held| *held == key(4))
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert_eq!(started(&mut schedule), [key(2), key(3), watch]);
        assert_eq!(started(&mut schedule), [key(1)]);
        assert!(started(&mut schedule).is_empty());
    }
}
