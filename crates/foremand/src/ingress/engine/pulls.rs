use foreman_git::ConflictCheck;
use foreman_protocol::{LaneResumeReason, MergeableLocal, WatchEvent};
use foreman_store::sidecar::PullFollowUp;
use foreman_store::tracker::PullEffects;
use foreman_store::{PullRecord, RepoRecord};
use tracing::warn;

use crate::error::ForemandResult;

use super::TrackerStateEngine;

#[derive(Clone, Copy)]
pub(in crate::ingress) enum HeadObservation {
    Metadata,
    Observed,
    LateSynchronize(i64),
}

pub(in crate::ingress) struct PullUpdate {
    pub head_sha: String,
    pub head_observation: HeadObservation,
    pub base_sha: String,
    pub base_ref: Option<String>,
    pub previous_base_ref: Option<String>,
    pub branch: String,
    pub state: String,
    pub draft: bool,
    pub auto_merge: bool,
    pub closing_issues: Vec<u64>,
    pub merge_sha: Option<String>,
    /// GitHub's time for the update, or 0 when it sent none.
    pub updated_at: i64,
}

impl PullUpdate {
    fn head_observed_at(&self) -> Option<i64> {
        match self.head_observation {
            HeadObservation::Metadata => None,
            HeadObservation::Observed => Some(self.updated_at),
            HeadObservation::LateSynchronize(at) => Some(at),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ingress) enum VisualQaInputs {
    Unchanged,
    /// The compared fields did not change, but no closing issue names the subject either. An edit
    /// can still have changed the `Refs` lines that do.
    Unlinked,
    /// Also when ingress has not seen the pull request before, even if a command stored it.
    Changed,
}

impl VisualQaInputs {
    fn compare(previous: Option<&PullRecord>, update: &PullUpdate) -> Self {
        let unchanged = |old: &PullRecord| {
            old.head_sha.eq_ignore_ascii_case(&update.head_sha)
                && old.base_sha.eq_ignore_ascii_case(&update.base_sha)
                && old.closing_issues == update.closing_issues
        };
        if !update.state.eq_ignore_ascii_case("open") {
            Self::Unchanged
        } else if !previous.is_some_and(unchanged) {
            Self::Changed
        } else if update.closing_issues.is_empty() {
            Self::Unlinked
        } else {
            Self::Unchanged
        }
    }
}

pub(in crate::ingress) struct PullTransition {
    pub head_sha: String,
    pub head_observation: HeadObservation,
    pub state: String,
    pub base_ref: Option<String>,
    pub base_sha_changed: bool,
    pub needs_conflict_check: bool,
    pub visual_qa_inputs: VisualQaInputs,
    pub newly_merged_or_closed: bool,
}

impl PullTransition {
    pub(in crate::ingress) fn targets(&self, branch: &str) -> bool {
        self.base_ref.as_deref().is_none_or(|name| name == branch)
    }
}

impl TrackerStateEngine<'_> {
    pub(in crate::ingress) fn targets_default_branch(&self, repo: &RepoRecord, pr: u64) -> bool {
        self.base_ref(&repo.repo, pr)
            .is_none_or(|name| name == repo.default_branch)
    }

    pub(super) fn base_ref(&self, repo: &str, pr: u64) -> Option<String> {
        self.ctx
            .base_refs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(repo)
            .and_then(|pulls| pulls.get(&pr).cloned())
    }

    fn remember_base_ref(&self, repo: &str, pr: u64, base_ref: Option<&str>, open: bool) {
        let mut refs = self.ctx.base_refs.lock().unwrap_or_else(|e| e.into_inner());
        if !open {
            if let Some(pulls) = refs.get_mut(repo) {
                pulls.remove(&pr);
                if pulls.is_empty() {
                    refs.remove(repo);
                }
            }
        } else if let Some(name) = base_ref {
            refs.entry(repo.to_owned())
                .or_default()
                .insert(pr, name.to_owned());
        }
    }

    /// GitHub's latest time at which the head in `update` is known to be current, if it is open.
    fn head_time(
        &self,
        repo: &str,
        pr: u64,
        previous: Option<&PullRecord>,
        update: &PullUpdate,
    ) -> Option<i64> {
        update
            .head_observed_at()
            .or_else(|| self.ctx.core.head_observed_at(repo, pr))
            .or_else(|| previous.map(|old| old.updated_at))
            .filter(|_| update.state.eq_ignore_ascii_case("open"))
    }

    fn remember_head(&self, repo: &str, pr: u64, head_time: Option<i64>) {
        match head_time {
            Some(at) => self.ctx.core.record_head_observed(repo, pr, at),
            None => {
                self.ctx.core.forget_head_observed(repo, pr);
                self.ctx.decided_arms.forget(repo, pr);
                self.ctx.unrecorded_arms.forget(repo, pr);
            }
        }
    }

    fn ordered_update(
        &self,
        repo: &str,
        pr: u64,
        previous: Option<&PullRecord>,
        prepare: impl FnOnce(Option<&PullRecord>, Option<i64>) -> Result<PullUpdate, &'static str>,
    ) -> Result<PullUpdate, &'static str> {
        let known_head = self.ctx.core.head_observed_at(repo, pr);
        let mut update = prepare(previous, known_head)?;
        let Some(old) = previous else {
            return Ok(update);
        };
        let merged = update.state.eq_ignore_ascii_case("merged");
        let moves_head =
            !old.head_sha.is_empty() && !old.head_sha.eq_ignore_ascii_case(&update.head_sha);
        if !merged && moves_head && update.head_observed_at() < known_head {
            return Err("stale_pr_head");
        }
        if update.updated_at < old.updated_at {
            if !merged {
                return Err("stale_out_of_order_pr_event");
            }
            update.updated_at = old.updated_at;
            update.auto_merge = old.auto_merge;
            update.closing_issues.clone_from(&old.closing_issues);
        }
        Ok(update)
    }

    pub(in crate::ingress) async fn apply_pull(
        &self,
        repo: &str,
        pr_number: u64,
        prepare: impl FnOnce(Option<&PullRecord>, Option<i64>) -> Result<PullUpdate, &'static str>,
    ) -> ForemandResult<Result<PullTransition, &'static str>> {
        let core = &self.ctx.core;
        let lock = core.pr_lock(repo, pr_number);
        let _guard = lock.lock().await;
        let previous = core.store.get_pull(repo, pr_number).await?;
        let update = match self.ordered_update(repo, pr_number, previous.as_ref(), prepare) {
            Ok(update) => update,
            Err(reason) => return Ok(Err(reason)),
        };
        let open = update.state.eq_ignore_ascii_case("open");
        let known_base = self.known_base_ref(repo, pr_number).await?;
        let first_observed = known_base.is_none();
        let prior_base = known_base.or(update.previous_base_ref.clone());
        let retargeted = prior_base
            .as_ref()
            .zip(update.base_ref.as_ref())
            .is_some_and(|(old, new)| old != new);
        let base_sha_changed = previous
            .as_ref()
            .is_some_and(|old| !old.base_sha.eq_ignore_ascii_case(&update.base_sha));
        let base_changed = retargeted || (prior_base.is_none() && base_sha_changed);
        let head_moved = previous
            .as_ref()
            .is_some_and(|old| !old.head_sha.eq_ignore_ascii_case(&update.head_sha));
        let base_ref = update.base_ref.clone();
        let newly_merged_or_closed = terminal_transition(previous.as_ref(), &update.state);
        let previous_open = previous
            .as_ref()
            .filter(|old| old.state.eq_ignore_ascii_case("open"));
        let opened_or_linked = open
            && previous_open.is_none_or(|old| {
                old.closing_issues.is_empty() && !update.closing_issues.is_empty()
            });
        let needs_conflict_check = open
            && (head_moved
                || base_changed
                || previous_open.is_none_or(|old| old.mergeable_local == MergeableLocal::Unknown));
        let same_target = previous_open.filter(|_| !first_observed && !retargeted);
        let transition = PullTransition {
            head_sha: update.head_sha.clone(),
            head_observation: update.head_observation,
            state: update.state.clone(),
            base_ref: base_ref.clone().or(prior_base),
            base_sha_changed,
            needs_conflict_check,
            visual_qa_inputs: VisualQaInputs::compare(same_target, &update),
            newly_merged_or_closed,
        };

        let merge_sha = update.merge_sha.clone();
        let head_time = self.head_time(repo, pr_number, previous.as_ref(), &update);
        let effects = self.pull_effects((repo, pr_number), previous.as_ref(), &update, retargeted);
        let pull = pull_record(repo, pr_number, previous, update, base_changed);
        let binding = opened_or_linked.then(|| pull.clone());
        self.ctx
            .persist_observed_pull(pull, merge_sha, effects)
            .await?;
        self.remember_base_ref(repo, pr_number, base_ref.as_deref(), open);
        self.remember_head(repo, pr_number, head_time);
        if let Some(pull) = binding
            && let Err(error) = self.ctx.lifecycle.bind_linked_pull(&pull).await
        {
            warn!(repo, pr_number, %error, "could not bind linked PR to lane");
        }
        self.update_pr_files(
            repo,
            pr_number,
            open,
            head_moved.then_some(transition.head_sha.as_str()),
        )
        .await;
        Ok(Ok(transition))
    }

    async fn known_base_ref(&self, repo: &str, pr: u64) -> ForemandResult<Option<String>> {
        match self.base_ref(repo, pr) {
            Some(name) => Ok(Some(name)),
            None => Ok(self.ctx.core.store.pull_base_ref(repo, pr).await?),
        }
    }

    fn pull_effects(
        &self,
        (repo, pr_number): (&str, u64),
        previous: Option<&PullRecord>,
        update: &PullUpdate,
        retargeted: bool,
    ) -> PullEffects {
        let ts_unix = self.ctx.core.clock.now_unix();
        let open = update.state.eq_ignore_ascii_case("open");
        let head = previous
            .filter(|old| {
                open && !old.head_sha.is_empty()
                    && !update.head_sha.is_empty()
                    && !old.head_sha.eq_ignore_ascii_case(&update.head_sha)
            })
            .map(|old| WatchEvent::PrHeadChanged {
                repo: repo.to_owned(),
                pr_number,
                previous_head_sha: old.head_sha.clone(),
                head_sha: update.head_sha.clone(),
                ts_unix,
            });
        let base_ref = update.base_ref.clone();
        let base = base_ref
            .clone()
            .filter(|_| open && retargeted)
            .map(|base_ref| WatchEvent::PrBaseChanged {
                repo: repo.to_owned(),
                pr_number,
                base_ref,
                ts_unix,
            });
        PullEffects {
            events: head.into_iter().chain(base).collect(),
            base_ref,
            ..PullEffects::default()
        }
    }

    async fn update_pr_files(
        &self,
        repo: &str,
        pr_number: u64,
        open: bool,
        moved_to: Option<&str>,
    ) {
        let store = &self.ctx.core.store;
        let (action, result) = match (open, moved_to) {
            (false, _) => (
                "remove closed",
                store.delete_pr_files(repo, pr_number).await.map(|_| ()),
            ),
            (true, Some(sha)) => (
                "invalidate stale",
                store
                    .invalidate_pr_files_if_head_differs(repo, pr_number, sha)
                    .await
                    .map(|_| ()),
            ),
            (true, None) => return,
        };
        if let Err(err) = result {
            warn!(repo, pr_number, error = %err, "failed to {action} PR files");
        }
    }

    pub(in crate::ingress) async fn apply_conflict_check(
        &self,
        name: &str,
        base_sha: &str,
        check: &ConflictCheck,
        now: i64,
    ) -> ForemandResult<ConflictOutcome> {
        let core = &self.ctx.core;
        let lock = core.pr_lock(name, check.pr_number);
        let guard = lock.lock().await;
        let repo = core.store.get_repo(name).await?;
        if !repo.is_some_and(|repo| {
            self.targets_default_branch(&repo, check.pr_number)
                && repo
                    .default_sha
                    .is_some_and(|sha| sha.eq_ignore_ascii_case(base_sha))
        }) {
            return Ok(ConflictOutcome::Stale);
        }
        let Some(pr) = core.store.get_pull(name, check.pr_number).await? else {
            return Ok(ConflictOutcome::Stale);
        };
        if !pr.state.eq_ignore_ascii_case("open")
            || !pr.head_sha.eq_ignore_ascii_case(&check.head_sha)
        {
            return Ok(ConflictOutcome::Stale);
        }
        let became_conflicting = check.mergeable == MergeableLocal::Conflicting
            && (pr.mergeable_local != MergeableLocal::Conflicting
                || pr.conflicting_files.as_ref() != Some(&check.conflicting_files)
                || pr.merge_base_sha != check.merge_base_sha);
        let effects = if became_conflicting {
            PullEffects {
                events: vec![WatchEvent::PrConflictDetected {
                    repo: name.to_owned(),
                    pr_number: check.pr_number,
                    base_sha: base_sha.to_owned(),
                    head_sha: check.head_sha.clone(),
                    ts_unix: now,
                }],
                follow_ups: vec![PullFollowUp::WakeLanes(LaneResumeReason::Conflict)],
                base_ref: None,
            }
        } else {
            PullEffects::default()
        };
        let checked = PullRecord {
            mergeable_local: check.mergeable,
            conflicting_files: (check.mergeable == MergeableLocal::Conflicting)
                .then(|| check.conflicting_files.clone()),
            merge_base_sha: check.merge_base_sha.clone().or(pr.merge_base_sha),
            ..pr
        };
        let owed = core.commit_pull(checked, effects).await?;
        drop(guard);
        self.settle_all(name, &owed).await;
        Ok(if became_conflicting {
            ConflictOutcome::BecameConflicting
        } else {
            ConflictOutcome::Applied
        })
    }
}

pub(in crate::ingress) enum ConflictOutcome {
    Stale,
    Applied,
    BecameConflicting,
}

fn terminal_transition(previous: Option<&PullRecord>, state: &str) -> bool {
    if state.eq_ignore_ascii_case("merged") {
        previous.is_none_or(|old| !old.state.eq_ignore_ascii_case("merged"))
    } else {
        state.eq_ignore_ascii_case("closed")
            && previous.is_none_or(|old| old.state.eq_ignore_ascii_case("open"))
    }
}

fn pull_record(
    repo: &str,
    pr: u64,
    previous: Option<PullRecord>,
    update: PullUpdate,
    base_changed: bool,
) -> PullRecord {
    let (mergeable_local, conflicting_files, merge_base_sha, checks_json, reviews_json) =
        match previous {
            Some(old) => {
                let head_moved = !old.head_sha.eq_ignore_ascii_case(&update.head_sha);
                let checks = if head_moved {
                    "[]".into()
                } else {
                    old.checks_json
                };
                if head_moved || base_changed {
                    (
                        MergeableLocal::Unknown,
                        None,
                        None,
                        checks,
                        old.reviews_json,
                    )
                } else {
                    (
                        old.mergeable_local,
                        old.conflicting_files,
                        old.merge_base_sha,
                        checks,
                        old.reviews_json,
                    )
                }
            }
            None => (
                MergeableLocal::Unknown,
                None,
                None,
                "[]".into(),
                "[]".into(),
            ),
        };
    PullRecord {
        repo: repo.to_owned(),
        number: pr,
        head_sha: update.head_sha,
        base_sha: update.base_sha,
        merge_base_sha,
        branch: update.branch,
        state: update.state,
        draft: update.draft,
        auto_merge: update.auto_merge,
        mergeable_local,
        conflicting_files,
        checks_json,
        reviews_json,
        closing_issues: update.closing_issues,
        updated_at: update.updated_at,
    }
}
