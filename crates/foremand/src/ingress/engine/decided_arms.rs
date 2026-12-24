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

/// The allowed arms of each open pull request that are not stored as owed yet, at most one for each
/// head. A late arm for an earlier head must not displace the arm of the current one.
#[derive(Default)]
pub(in crate::ingress) struct UnrecordedArms(ByPull<Vec<AllowedArm>>);

impl UnrecordedArms {
    pub(super) fn of(&self, repo: &str) -> Vec<AllowedArm> {
        let arms = entries(&self.0);
        let of_repo = arms.iter().filter(|((name, _), _)| name == repo);
        of_repo.flat_map(|(_, kept)| kept).cloned().collect()
    }

    /// Of two arms for the same head, keeps the one that a later pass allowed.
    pub(super) fn keep(&self, repo: &str, arm: AllowedArm) {
        let mut arms = entries(&self.0);
        let kept = arms.entry((repo.to_owned(), arm.pr)).or_default();
        match kept.iter_mut().find(|known| known.head == arm.head) {
            Some(known) => known.since = known.since.max(arm.since),
            None => kept.push(arm),
        }
    }

    /// Leaves an arm that a later pass allowed.
    pub(super) fn remove(&self, repo: &str, arm: &AllowedArm) {
        entries(&self.0).retain(|(name, _), kept| {
            if name == repo {
                kept.retain(|known| known != arm);
            }
            !kept.is_empty()
        });
    }

    pub(super) fn forget(&self, repo: &str, pr: u64) {
        entries(&self.0).remove(&(repo.to_owned(), pr));
    }
}

fn entries<T>(arms: &ByPull<T>) -> MutexGuard<'_, HashMap<(String, u64), T>> {
    arms.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(pr: u64, head: &str, since: u64) -> AllowedArm {
        let head = head.to_owned();
        AllowedArm { pr, head, since }
    }

    #[test]
    fn unrecorded_arms_are_kept_and_removed_per_head() {
        let arms = UnrecordedArms::default();
        let kept = |repo| {
            let mut kept = arms.of(repo);
            kept.sort_by_key(|arm| (arm.pr, arm.head.clone()));
            kept.into_iter()
                .map(|arm| (arm.pr, arm.head, arm.since))
                .collect::<Vec<_>>()
        };
        let entry = |pr, head: &str, since| (pr, head.to_owned(), since);
        for (repo, arm) in [
            ("a/a", arm(1, "new", 3)),
            ("a/a", arm(1, "new", 2)),
            ("a/a", arm(1, "old", 1)),
            ("a/a", arm(2, "new", 1)),
            ("b/b", arm(1, "new", 3)),
        ] {
            arms.keep(repo, arm);
        }
        let other_pull = entry(2, "new", 1);
        let (new, old) = (entry(1, "new", 3), entry(1, "old", 1));
        assert_eq!(kept("a/a"), [new.clone(), old, other_pull.clone()]);

        arms.remove("a/a", &arm(1, "new", 2));
        arms.remove("a/a", &arm(1, "old", 1));
        assert_eq!(kept("a/a"), [new.clone(), other_pull.clone()]);

        arms.keep("a/a", arm(1, "old", 1));
        arms.forget("a/a", 1);
        assert_eq!(kept("a/a"), [other_pull]);
        arms.remove("a/a", &arm(2, "new", 1));
        assert_eq!((kept("a/a"), kept("b/b")), (Vec::new(), vec![new]));
        assert_eq!(entries(&arms.0).len(), 1);
    }
}
