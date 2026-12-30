use std::collections::VecDeque;

const MAX_VERIFIED_PULLS: usize = 512;

/// A pull request that GitHub confirmed belongs to `issue` while its head was `head`.
pub struct VerifiedPull {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub issue: u64,
}

impl VerifiedPull {
    fn is(&self, repo: &str, pr: u64) -> bool {
        self.pr == pr && self.repo.eq_ignore_ascii_case(repo)
    }
}

/// The current head of each pull request whose issue GitHub confirmed, oldest first.
#[derive(Default)]
pub struct VerifiedPulls {
    pulls: VecDeque<VerifiedPull>,
    observations: u64,
}

impl VerifiedPulls {
    /// Take this before a live read of a pull request, and pass it to [`Self::confirm`].
    pub fn observations(&self) -> u64 {
        self.observations
    }

    /// Whether `issue` owns the pull request at `head`, or at any head when `head` is `None`.
    pub fn confirms(&self, repo: &str, pr: u64, head: Option<&str>, issue: u64) -> bool {
        self.pulls.iter().any(|known| {
            known.issue == issue
                && known.is(repo, pr)
                && head.is_none_or(|head| known.head.eq_ignore_ascii_case(head))
        })
    }

    /// Every read of a pull request reports its head here, so that a displaced head is not trusted.
    pub fn observe(&mut self, repo: &str, pr: u64, head: &str) {
        self.observations += 1;
        self.pulls
            .retain(|known| !known.is(repo, pr) || known.head.eq_ignore_ascii_case(head));
    }

    /// Trusts `pull` unless another read was observed since `observations_before`, because the
    /// order of overlapping reads is unknown.
    pub fn confirm(&mut self, pull: VerifiedPull, observations_before: u64) {
        let overlapped_another_read = self.observations != observations_before;
        self.observe(&pull.repo, pull.pr, &pull.head);
        if overlapped_another_read {
            return;
        }
        self.pulls.retain(|known| !known.is(&pull.repo, pull.pr));
        if self.pulls.len() == MAX_VERIFIED_PULLS {
            self.pulls.pop_front();
        }
        self.pulls.push_back(pull);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(repo: &str, pr: u64, head: &str) -> VerifiedPull {
        VerifiedPull {
            repo: repo.to_owned(),
            pr,
            head: head.to_owned(),
            issue: 7,
        }
    }

    #[test]
    fn confirmed_owners_are_bounded_and_match_the_named_head() {
        let mut known = VerifiedPulls::default();
        for pr in 1..=MAX_VERIFIED_PULLS as u64 + 1 {
            for repo in ["acme/app", "ACME/app"] {
                known.confirm(pull(repo, pr, "ab"), known.observations());
            }
        }
        for (repo, pr, head, issue, confirmed) in [
            ("Acme/App", 1, None, 7, false),
            ("Acme/App", 2, None, 7, true),
            ("Acme/App", 2, Some("AB"), 7, true),
            ("Acme/App", 2, Some("cd"), 7, false),
            ("Acme/App", 2, Some("ab"), 8, false),
            ("acme/other", 2, Some("ab"), 7, false),
        ] {
            assert_eq!(
                known.confirms(repo, pr, head, issue),
                confirmed,
                "{repo} {pr} {head:?} {issue}"
            );
        }
        assert_eq!(known.pulls.len(), MAX_VERIFIED_PULLS);
    }

    #[test]
    fn overlapping_lookups_never_bring_a_displaced_head_back() {
        for (first, second, third, trusted) in [
            ("new", "old", "old", None),
            ("old", "new", "new", None),
            ("new", "new", "old", None),
            ("new", "new", "new", Some("new")),
        ] {
            let mut known = VerifiedPulls::default();
            known.confirm(pull("acme/other", 1, "old"), 0);
            let before = known.observations();
            for head in [first, second, third] {
                known.confirm(pull("acme/app", 1, head), before);
            }
            for head in ["old", "new"] {
                assert_eq!(
                    known.confirms("acme/app", 1, Some(head), 7),
                    trusted == Some(head),
                    "{first} {second} {third}: {head}"
                );
            }
            assert!(known.confirms("acme/other", 1, Some("old"), 7));
            known.confirm(pull("acme/app", 1, "new"), known.observations());
            assert!(known.confirms("acme/app", 1, Some("new"), 7));
        }
    }
}
