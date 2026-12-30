mod attention;
mod health;
mod pulls;
pub(super) mod rate_limit;
mod sidecars;

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::mem;
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_contract::config::parse_config;
use foreman_contract::planner::{Plan, RefinementPlan};
use foreman_contract::pr_attention::is_gate_label;
use foreman_contract::snapshot::{MainCommit, Snapshot};
use foreman_protocol::WatchEvent;
use foreman_store::sidecar::MergedPull;
use foreman_store::tracker::PullEffects;
use foreman_store::{PullRecord, RepoRecord, WatchCommit};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::core::wakes::{Wake, WakeCause, WakeKey};
use crate::core::{DaemonCore, LoadedRepoState};
use crate::daemon::sidecar_events::SidecarObservations;
use crate::error::{ForemandError, ForemandResult};
use crate::scheduler::is_coding_lane_state;
use crate::sidecar::{detected_release_source, main_commits_from_stored};

use self::attention::AttentionState;
use self::health::{HealthObservation, HealthState};
use self::pulls::PullState;
use self::sidecars::SidecarWatchState;
pub(super) use self::sidecars::{HeldCheck, OpenPulls, PullHold, StoredGate};
use super::{DeltaPullMergeState, SyncContext};

const COMPARISON_BUDGET: Duration = Duration::from_secs(60);

/// Merges that a watch pass has not saved yet, by pull request.
#[derive(Default)]
pub(super) struct MergeCommits(BTreeMap<u64, ObservedMerge>);

#[derive(Clone, PartialEq)]
struct ObservedMerge {
    sha: Option<String>,
    /// Only for the first observation of the merge.
    base: Option<MergedPull>,
}

impl MergeCommits {
    fn get(&self, pr: &u64) -> Option<&String> {
        self.0.get(pr)?.sha.as_ref()
    }
}

pub(super) enum WatchSource {
    Webhook,
    Catchup,
    Wake,
}

#[derive(Clone, Copy)]
enum Readiness {
    Project,
    /// Limits the wait for comparisons. When one is missing, keeps the previous readiness and
    /// fails after the commit.
    RequireFreshness,
}

#[derive(Default, Deserialize, Serialize)]
struct RepoWatchState {
    pulls: PullState,
    gates: IssueGates,
    #[serde(default)]
    work: Option<WorkState>,
    #[serde(default)]
    health: Option<HealthState>,
    #[serde(default)]
    attention: Option<AttentionState>,
    #[serde(default)]
    sidecars: SidecarWatchState,
    #[serde(default)]
    closing: ClosingMerges,
}

/// Announces each hold that the current head of its pull request does not have yet. With `owed`, the
/// pull requests that still owe an assessment, it also announces the gates that wait for nothing
/// any more. Returns `false` if the repository is not watched yet.
///
/// The caller must not hold the watch lock.
pub(super) async fn hold_pulls(
    core: &DaemonCore,
    repo: &str,
    holds: Vec<PullHold>,
    owed: Option<BTreeSet<u64>>,
) -> ForemandResult<bool> {
    let lock = core.watch_reconcile_lock(repo);
    let _guard = lock.lock().await;
    if !core.store.has_repo_watch_state(repo).await? {
        return Ok(false);
    }
    let pulls = core.store.list_pulls(repo, Some("open")).await?;
    let release = owed.is_some();
    let open = OpenPulls::new(&pulls, owed.unwrap_or_default(), core.reviewer_app_id());
    let now = core.clock.now_unix();
    let name = repo.to_owned();
    let announce = move |saved: Option<Option<RepoWatchState>>| {
        let mut state = saved.flatten();
        let mut events = Vec::new();
        if let Some(state) = &mut state {
            let mut signal = Signals {
                repo: &name,
                now,
                events: &mut events,
            };
            for hold in holds {
                state.sidecars.hold(hold, now, &open, &mut signal);
            }
            if release {
                state.sidecars.release_gates(&open, &mut signal);
            }
        }
        (state, events)
    };
    core.commit_watch_state(repo, now, announce).await?;
    Ok(true)
}

/// When the default branch last merged a pull request that closes the issue, by issue.
type ClosingMerges = BTreeMap<u64, i64>;

type IssueGates = BTreeMap<u64, BTreeSet<String>>;

struct Observation {
    repo: String,
    now: i64,
    pulls: PullState,
    pull_numbers: BTreeSet<u64>,
    main_commit_window: BTreeSet<String>,
    gates: IssueGates,
    work: Option<WorkState>,
    health: Option<HealthObservation>,
    attention: Option<AttentionState>,
    disarmed_limit: Option<u64>,
    sidecars: SidecarObservations,
    open_pulls: OpenPulls,
    default_qa: Option<Vec<MainCommit>>,
    closing: ClosingEvidence,
}

#[derive(Default)]
struct ClosingEvidence {
    merges: ClosingMerges,
    /// When GitHub last changed each open issue.
    open_issues: BTreeMap<u64, i64>,
}

impl SyncContext {
    fn awaiting_first_sync(&self, record: &RepoRecord) -> bool {
        self.delta_syncer.is_some() && record.last_sync_at.is_none()
    }

    /// The caller must not hold the watch lock: a sync takes it while holding the sync lock.
    async fn wait_for_sync_in_flight(&self, repo: &str) {
        drop(self.core.repo_sync_lock(repo).lock().await);
    }

    pub(super) async fn seed_repo_watch_state(&self, record: &RepoRecord) -> ForemandResult<()> {
        if self.awaiting_first_sync(record) {
            return Ok(());
        }
        let repo = record.repo.as_str();
        let lock = self.core.watch_reconcile_lock(repo);
        let _guard = lock.lock().await;
        if !self.core.store.has_repo_watch_state(repo).await? {
            self.reconcile_watch_snapshot(
                record,
                Vec::new(),
                SidecarObservations::default(),
                Readiness::Project,
            )
            .await?;
        }
        Ok(())
    }

    /// Completes the health failures that an older release saved, from the commits stored with
    /// them. Call before the first sync replaces those commits.
    pub(super) async fn complete_saved_health(&self, record: &RepoRecord) -> ForemandResult<()> {
        let repo = record.repo.as_str();
        let store = &self.core.store;
        let lock = self.core.watch_reconcile_lock(repo);
        let _guard = lock.lock().await;
        let config = record.config_yaml.as_deref();
        let Some(config) = config.and_then(|yaml| parse_config(yaml).ok()) else {
            return Ok(());
        };
        let Some(commits) = store.list_main_health_commits(repo).await? else {
            return Ok(());
        };
        if !store.has_repo_watch_state(repo).await? {
            return Ok(());
        }
        let observed = HealthObservation::new(
            main_commits_from_stored(commits),
            &config,
            detected_release_source(record).as_ref(),
        );
        let now = self.core.clock.now_unix();
        let name = repo.to_owned();
        let complete = move |saved: Option<Option<RepoWatchState>>| {
            let mut state = saved.flatten();
            let health = state.as_mut().and_then(|state| state.health.as_mut());
            let acknowledged_notices = health.map_or_else(Vec::new, |health| {
                observed.complete_saved_failures(&name, health)
            });
            WatchCommit {
                state,
                events: Vec::new(),
                acknowledged_notices,
            }
        };
        self.core.commit_watch_state(repo, now, complete).await
    }

    /// Returns the kinds of the events it committed.
    pub(super) async fn reconcile_repo_transitions(
        &self,
        repo: &str,
        merge_states: Vec<DeltaPullMergeState>,
        source: WatchSource,
    ) -> ForemandResult<Vec<&'static str>> {
        let store = &self.core.store;
        let lock = self.core.watch_reconcile_lock(repo);
        let guard = lock.lock().await;
        let record = store
            .get_repo(repo)
            .await?
            .ok_or_else(|| ForemandError::NotFound {
                entity: "repo",
                key: repo.to_owned(),
            })?;
        let (_guard, record) =
            if matches!(source, WatchSource::Wake) && record.last_sync_at.is_none() {
                drop(guard);
                self.wait_for_sync_in_flight(repo).await;
                let guard = lock.lock().await;
                let Some(record) = store.get_repo(repo).await? else {
                    return Ok(Vec::new());
                };
                (guard, record)
            } else {
                (guard, record)
            };
        let held = match source {
            WatchSource::Webhook => {
                self.awaiting_first_sync(&record) && !store.has_repo_watch_state(repo).await?
            }
            WatchSource::Catchup => false,
            WatchSource::Wake => record.last_sync_at.is_none(),
        };
        if held {
            return Ok(Vec::new());
        }
        let readiness = match source {
            WatchSource::Webhook | WatchSource::Catchup => Readiness::Project,
            WatchSource::Wake => Readiness::RequireFreshness,
        };
        let sidecars = SidecarObservations::default();
        self.reconcile_watch_snapshot(&record, merge_states, sidecars, readiness)
            .await
    }

    pub(crate) async fn reconcile_sidecar_observations(
        &self,
        repo: &str,
        feeds: SidecarObservations,
    ) -> ForemandResult<bool> {
        let lock = self.core.watch_reconcile_lock(repo);
        let _guard = lock.lock().await;
        let Some(record) = self.core.store.get_repo(repo).await? else {
            return Ok(false);
        };
        if self.awaiting_first_sync(&record) {
            return Ok(false);
        }
        self.reconcile_watch_snapshot(&record, Vec::new(), feeds, Readiness::Project)
            .await?;
        Ok(true)
    }

    /// Stages the merge before its terminal pull row can be observed by a watch pass. The caller
    /// holds the pull request's lock.
    pub(super) async fn persist_observed_pull(
        &self,
        pull: PullRecord,
        merge_sha: Option<String>,
        effects: PullEffects,
    ) -> ForemandResult<()> {
        if !pull.state.eq_ignore_ascii_case("merged") {
            return self.core.commit_pull(pull, effects).await.map(drop);
        }
        let repo = pull.repo.clone();
        let pr = pull.number;
        let store = &self.core.store;
        let previous = store.get_pull(&repo, pr).await?;
        let base = if previous.is_some_and(|old| old.state.eq_ignore_ascii_case("merged")) {
            None
        } else {
            match effects.base_ref.clone() {
                Some(named) => Some(named),
                None => store.pull_base_ref(&repo, pr).await?,
            }
        }
        .map(|base_ref| MergedPull {
            base_ref,
            merged_at: pull.updated_at,
        });
        if merge_sha.is_none() && base.is_none() {
            return self.core.commit_pull(pull, effects).await.map(drop);
        }
        let merge = ObservedMerge {
            sha: merge_sha,
            base,
        };
        let inserted = match self
            .pending_merges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(repo.clone())
            .or_default()
            .0
            .entry(pr)
        {
            Entry::Vacant(slot) => {
                slot.insert(merge.clone());
                true
            }
            Entry::Occupied(mut slot) => {
                let staged = slot.get_mut();
                staged.sha = staged.sha.take().or_else(|| merge.sha.clone());
                false
            }
        };
        let result = self.core.commit_pull(pull, effects).await;
        if inserted && result.is_err() {
            self.clear_saved_merges(&repo, &MergeCommits([(pr, merge)].into()));
        }
        result.map(drop)
    }

    async fn load_watch_rows(
        &self,
        record: &RepoRecord,
        readiness: Readiness,
    ) -> ForemandResult<(LoadedRepoState, bool)> {
        let core = &self.core;
        let compared = core.load_repo_state_with_freshness(record, true, None);
        match readiness {
            Readiness::Project => Ok((compared.await?, true)),
            Readiness::RequireFreshness => match timeout(COMPARISON_BUDGET, compared).await {
                Ok(rows) => Ok((rows?, true)),
                Err(_) => Ok((core.load_repo_state(record, true).await?, false)),
            },
        }
    }

    fn open_pulls(&self, repo: &str, pulls: &[PullRecord]) -> OpenPulls {
        let owed = self.visual_qa_jobs.owed_pulls(repo);
        OpenPulls::new(pulls, owed, self.core.reviewer_app_id())
    }

    async fn reconcile_watch_snapshot(
        &self,
        record: &RepoRecord,
        merge_states: Vec<DeltaPullMergeState>,
        sidecars: SidecarObservations,
        readiness: Readiness,
    ) -> ForemandResult<Vec<&'static str>> {
        let core = &self.core;
        let repo = record.repo.as_str();
        let notices = core.pr_only_notices(repo).await?;
        let stored_merges = core.store.merged_pulls(repo).await?;
        let (rows, compared) = self.load_watch_rows(record, readiness).await?;
        let now = rows.now_utc.timestamp();
        let config = record
            .config_yaml
            .as_deref()
            .and_then(|yaml| parse_config(yaml).ok());
        let snapshot = rows.build_snapshot_with_config(record, config.as_ref());
        let exclude_issues = core.excluded_issue_numbers(repo, &rows.issues, None);
        let mut computed = config
            .as_ref()
            .map(|_| rows.plan(record, None, Some(&exclude_issues), None))
            .transpose()?;
        let findings = computed.as_mut().map(|plan| &mut plan.pr_attention);
        core.settle_pr_only(record, &notices, &rows, findings)
            .await?;
        self.lifecycle.halt_armed_lanes(Some(repo)).await?;
        let next_timed_change = computed.as_ref().and_then(|c| c.next_timed_change);
        let unverified = !compared || computed.as_ref().is_some_and(|c| c.freshness_unavailable);
        let keep_readiness = matches!(readiness, Readiness::RequireFreshness) && unverified;
        let idle = !rows
            .lanes
            .iter()
            .any(|lane| is_coding_lane_state(lane.state));
        let merge_commits = self.visible_merge_commits(repo, &rows.pulls);
        let default_qa = config
            .as_ref()
            .and_then(|cfg| cfg.visual_qa.as_ref())
            .filter(|_| !core.config.visual_qa.is_disabled())
            .map(|_| snapshot.main_commits.clone().unwrap_or_default());
        let observed = Observation {
            repo: repo.to_owned(),
            now,
            gates: issue_gates(&snapshot),
            pulls: PullState::observe(&rows, &merge_commits, merge_states),
            pull_numbers: rows.pulls.iter().map(|pr| pr.number).collect(),
            main_commit_window: rows
                .main_commits
                .iter()
                .flatten()
                .map(|c| c.oid.clone())
                .collect(),
            work: computed
                .as_ref()
                .filter(|_| !keep_readiness)
                .map(|c| WorkState::new(&c.plan, idle)),
            attention: computed.map(|c| AttentionState::new(c.pr_attention)),
            health: config.as_ref().map(|cfg| {
                HealthObservation::new(
                    snapshot.main_commits.unwrap_or_default(),
                    cfg,
                    detected_release_source(record).as_ref(),
                )
            }),
            disarmed_limit: config.map(|cfg| cfg.lanes.disarmed_alert_minutes),
            sidecars,
            open_pulls: self.open_pulls(repo, &rows.pulls),
            default_qa,
            closing: ClosingEvidence::new(record, &rows, &stored_merges, &merge_commits),
        };
        let (report, kinds) = oneshot::channel();
        core.commit_watch_state(repo, now, |previous| {
            let commit = observed.reconcile(previous);
            let _ = report.send(commit.events.iter().map(WatchEvent::kind_str).collect());
            commit
        })
        .await?;
        self.clear_saved_merges(repo, &merge_commits);
        self.wake_at_change(repo, next_timed_change);
        if keep_readiness {
            return Err(ForemandError::Plan(
                "readiness not projected: a lane base comparison is unavailable".to_owned(),
            ));
        }
        Ok(kinds.await.unwrap_or_default())
    }

    fn wake_at_change(&self, repo: &str, change: Option<DateTime<Utc>>) {
        if let Some(change) = change {
            let key = WakeKey::Watch {
                repo: repo.to_owned(),
            };
            let wake = Wake {
                at: change.timestamp(),
                cause: WakeCause::ThresholdAhead,
            };
            self.core.wakes.raise(&key, wake);
        }
    }

    fn visible_merge_commits(&self, repo: &str, pulls: &[PullRecord]) -> MergeCommits {
        let pending = self
            .pending_merges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(merges) = pending.get(repo) else {
            return MergeCommits::default();
        };
        let visible = pulls
            .iter()
            .filter(|pr| pr.state.eq_ignore_ascii_case("merged"))
            .filter_map(|pr| Some((pr.number, merges.0.get(&pr.number)?.clone())));
        MergeCommits(visible.collect())
    }

    fn clear_saved_merges(&self, repo: &str, saved: &MergeCommits) {
        if saved.0.is_empty() {
            return;
        }
        let mut pending = self
            .pending_merges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(merges) = pending.get_mut(repo) {
            merges.0.retain(|pr, merge| saved.0.get(pr) != Some(merge));
            if merges.0.is_empty() {
                pending.remove(repo);
            }
        }
    }
}

impl Observation {
    fn reconcile(mut self, previous: Option<RepoWatchState>) -> WatchCommit<RepoWatchState> {
        let seeded = previous.is_some();
        let mut previous = previous.unwrap_or_default();
        let closing = self.closing.unclosed(mem::take(&mut previous.closing));
        if let Some(work) = &mut self.work {
            work.ready.retain(|issue| !closing.contains_key(issue));
        }
        let mut events = Vec::new();
        let mut signal = Signals {
            repo: &self.repo,
            now: self.now,
            events: &mut events,
        };

        self.pulls.remember_merges(
            &previous.pulls,
            &self.pull_numbers,
            &self.main_commit_window,
        );
        if seeded {
            self.pulls.diff(&previous, &self.gates, &mut signal);
            diff_gates(&previous.gates, &self.gates, &mut signal);
        }

        if let Some((before, after)) = previous.work.as_ref().zip(self.work.as_ref()) {
            after.diff(before, &mut signal);
        }
        let attention = match self.attention {
            Some(current) => Some(current.reconcile(
                previous.attention.as_ref(),
                (&self.pulls, &previous.pulls),
                self.disarmed_limit,
                &mut signal,
            )),
            None => previous.attention,
        };
        let (health, acknowledged_notices) = match self.health {
            Some(current) => {
                let (health, notices) =
                    current.reconcile(previous.health, &self.pulls, &mut signal);
                (Some(health), notices)
            }
            None => (previous.health, Vec::new()),
        };
        let sidecars = previous.sidecars.reconcile(
            self.sidecars,
            self.default_qa,
            (&self.pulls, &self.open_pulls),
            &mut signal,
        );

        if !seeded {
            events.clear();
        }
        WatchCommit {
            state: RepoWatchState {
                pulls: self.pulls,
                gates: self.gates,
                work: self.work.or(previous.work),
                health,
                attention,
                sidecars,
                closing,
            },
            events,
            acknowledged_notices,
        }
    }
}

impl ClosingEvidence {
    /// The stored merges cover a restart. The staged ones cover a merge that the store dropped
    /// because no lane needs it, or that it received after `stored` was read.
    fn new(
        record: &RepoRecord,
        rows: &LoadedRepoState,
        stored: &BTreeMap<u64, MergedPull>,
        staged: &MergeCommits,
    ) -> Self {
        let mut evidence = Self::default();
        for pr in &rows.pulls {
            let staged = staged.0.get(&pr.number).and_then(|m| m.base.as_ref());
            let Some(merge) = stored.get(&pr.number).or(staged).filter(|merge| {
                pr.state.eq_ignore_ascii_case("merged") && merge.base_ref == record.default_branch
            }) else {
                continue;
            };
            for &issue in &pr.closing_issues {
                keep_latest(&mut evidence.merges, issue, merge.merged_at);
            }
        }
        let open = rows.issues.iter();
        let open = open.filter(|issue| issue.state.eq_ignore_ascii_case("open"));
        evidence.open_issues = open.map(|issue| (issue.number, issue.updated_at)).collect();
        evidence
    }

    /// Merges whose issue GitHub has yet to close. A time that equals the merge's proves no reopen,
    /// because GitHub's times have a resolution of one second.
    fn unclosed(&self, mut closing: ClosingMerges) -> ClosingMerges {
        for (&issue, &merged_at) in &self.merges {
            keep_latest(&mut closing, issue, merged_at);
        }
        closing.retain(|issue, merged_at| {
            let changed_at = self.open_issues.get(issue);
            changed_at.is_some_and(|changed_at| changed_at <= merged_at)
        });
        closing
    }
}

fn keep_latest(closing: &mut ClosingMerges, issue: u64, merged_at: i64) {
    let latest = closing.entry(issue).or_insert(merged_at);
    *latest = merged_at.max(*latest);
}

struct Signals<'a> {
    repo: &'a str,
    now: i64,
    events: &'a mut Vec<WatchEvent>,
}

fn issue_gates(snapshot: &Snapshot) -> IssueGates {
    snapshot
        .issues
        .iter()
        .map(|issue| {
            let gates = issue
                .labels
                .iter()
                .filter(|label| is_gate_label(label))
                .map(|label| label.to_ascii_lowercase())
                .collect();
            (issue.number, gates)
        })
        .collect()
}

fn diff_gates(before: &IssueGates, after: &IssueGates, signal: &mut Signals<'_>) {
    for (&issue, gates) in after {
        if let Some(old) = before.get(&issue) {
            signal
                .events
                .extend(old.difference(gates).map(|gate| WatchEvent::GateCleared {
                    repo: signal.repo.to_owned(),
                    issue,
                    gate: gate.clone(),
                    ts_unix: signal.now,
                }));
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
struct WorkState {
    ready: BTreeSet<u64>,
    refinable: BTreeSet<u64>,
    refinement: RefinementPlan,
    idle: bool,
    paused: bool,
    goal_pauses: BTreeSet<u64>,
}

impl Default for WorkState {
    fn default() -> Self {
        Self {
            ready: BTreeSet::new(),
            refinable: BTreeSet::new(),
            refinement: RefinementPlan {
                count: 0,
                candidates: Vec::new(),
            },
            idle: true,
            paused: false,
            goal_pauses: BTreeSet::new(),
        }
    }
}

impl WorkState {
    fn new(plan: &Plan, idle: bool) -> Self {
        Self {
            ready: plan.ready.iter().map(|entry| entry.number).collect(),
            refinable: plan.refinable.iter().map(|entry| entry.number).collect(),
            refinement: plan.refinement.clone(),
            idle,
            paused: plan.paused,
            goal_pauses: plan.goal_pauses.iter().map(|entry| entry.number).collect(),
        }
    }

    fn diff(&self, old: &Self, signal: &mut Signals<'_>) {
        signal
            .events
            .extend(
                self.ready
                    .difference(&old.ready)
                    .map(|&issue| WatchEvent::BecameReady {
                        repo: signal.repo.to_owned(),
                        issue,
                        ts_unix: signal.now,
                    }),
            );
        if self.actionable() && self.refinement_changed(old) {
            signal.events.push(WatchEvent::RefinableChanged {
                repo: signal.repo.to_owned(),
                issues: self.refinable.iter().copied().collect(),
                candidates: self.refinement.candidates.clone(),
                ts_unix: signal.now,
            });
        }
        if self.paused != old.paused {
            signal.pause(self.paused, None);
        }
        for &goal in self.goal_pauses.difference(&old.goal_pauses) {
            signal.pause(true, Some(goal));
        }
        for &goal in old.goal_pauses.difference(&self.goal_pauses) {
            signal.pause(false, Some(goal));
        }
    }

    fn actionable(&self) -> bool {
        self.refinement.count > 0 && !self.refinement.candidates.is_empty()
    }

    fn refinement_changed(&self, old: &Self) -> bool {
        !old.actionable()
            || self.refinable != old.refinable
            || self.refinement.candidates != old.refinement.candidates
            || (self.idle && !old.idle)
    }
}

impl Signals<'_> {
    fn pause(&mut self, paused: bool, issue: Option<u64>) {
        let repo = self.repo.to_owned();
        let ts_unix = self.now;
        self.events.push(if paused {
            WatchEvent::Paused {
                repo,
                issue,
                ts_unix,
            }
        } else {
            WatchEvent::Resumed {
                repo,
                issue,
                ts_unix,
            }
        });
    }
}

#[cfg(test)]
mod tests;
