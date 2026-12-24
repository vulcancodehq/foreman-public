use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use foreman_store::sidecar::OwedFollowUp;

type ByPull<T> = Mutex<HashMap<(String, u64), T>>;

/// The last arm of each open pull request that ended for good, because it parked a lane or because
/// GitHub refused it. An arm that was not needed yet does not count. Later arms have higher IDs.
/// An arm can still be stored after that, if its removal failed.
#[derive(Default)]
pub(in crate::ingress) struct DecidedArms(ByPull<u64>);

impl DecidedArms {
    /// Returns the lowest ID that an arm decided after this call can have.
    pub(super) fn next(&self, repo: &str, pr: u64) -> u64 {
        let last = entries(&self.0).get(&(repo.to_owned(), pr)).copied();
        last.unwrap_or_default() + 1
    }

    /// Whether the arm with the ID `since`, or a later one, was decided.
    pub(super) fn decided_since(&self, repo: &str, pr: u64, since: u64) -> bool {
        self.next(repo, pr) > since
    }

    pub(super) fn record(&self, repo: &str, arm: &OwedFollowUp) {
        entries(&self.0).insert((repo.to_owned(), arm.pr), arm.id());
    }

    pub(super) fn forget(&self, repo: &str, pr: u64) {
        entries(&self.0).remove(&(repo.to_owned(), pr));
    }
}

/// An arm that a Visual QA pass allowed for `head`. It lapses if the arm with the ID `since`, or a
/// later one, is decided first.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::ingress) struct AllowedArm {
    pub pr: u64,
    pub head: String,
    pub since: u64,
}

/// The allowed arm of each open pull request that is not stored as owed yet.
#[derive(Default)]
pub(in crate::ingress) struct UnrecordedArms(ByPull<AllowedArm>);

impl UnrecordedArms {
    pub(super) fn of(&self, repo: &str) -> Vec<AllowedArm> {
        let arms = entries(&self.0);
        let of_repo = arms.iter().filter(|((name, _), _)| name == repo);
        of_repo.map(|(_, arm)| arm.clone()).collect()
    }

    pub(super) fn keep(&self, repo: &str, arm: AllowedArm) {
        entries(&self.0).insert((repo.to_owned(), arm.pr), arm);
    }

    /// Leaves an arm that a later pass allowed.
    pub(super) fn remove(&self, repo: &str, arm: &AllowedArm) {
        entries(&self.0).retain(|(name, _), kept| name != repo || kept != arm);
    }

    pub(super) fn forget(&self, repo: &str, pr: u64) {
        entries(&self.0).remove(&(repo.to_owned(), pr));
    }
}

fn entries<T>(arms: &ByPull<T>) -> MutexGuard<'_, HashMap<(String, u64), T>> {
    arms.lock().unwrap_or_else(|e| e.into_inner())
}
