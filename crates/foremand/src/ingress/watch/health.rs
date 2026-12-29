use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::{iter, mem};

use foreman_contract::config::ForemanConfig;
use foreman_contract::health::{
    CheckIdentity, CheckPolicy, Classification, CommitHealthStatus, CompletedHealthStatus,
    HealthPolicy, Incident, LastCompletedHealth, ReleaseSource, WatchCheck, WatchCommit,
    classify_commit, classify_release, deciding_release, health_policy, incident_fingerprint,
    main_health, proves_recovery, reported_checks,
};
use foreman_contract::snapshot::MainCommit;
use foreman_protocol::events::{HealthIncidentCheck, HealthIncidentSummary};
use foreman_protocol::{HealthStatus, ReleaseLifecycleState, WatchEvent};
use serde::{Deserialize, Deserializer, Serialize};

use crate::core::DaemonCore;

use super::Signals;
use super::pulls::PullState;

pub(super) const REMEMBERED_COMMITS: usize = 100;
/// Bounds one search for a set of failed checks. It covers every set of up to 13 checks.
const MAX_CHECKS_COMPARED: usize = 4096 * 13;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct HealthState {
    source: HealthHistory,
    release: HealthHistory,
    /// Newest first.
    commits: Vec<String>,
}

type HealthHistory = BTreeMap<String, TerminalHealth>;

#[derive(Deserialize, Serialize)]
struct TerminalHealth {
    status: CompletedHealthStatus,
    /// Identifies the commit's failure until its recovery is announced.
    #[serde(default)]
    fingerprint: Option<String>,
    /// Every check seen failing while the failure is open.
    #[serde(
        default,
        deserialize_with = "saved_identities",
        skip_serializing_if = "Vec::is_empty"
    )]
    failing: Vec<CheckIdentity>,
    #[serde(default)]
    evidence: Evidence,
}

/// Older releases saved commit statuses without a creator as `status:github`.
fn saved_identities<'de, D: Deserializer<'de>>(saved: D) -> Result<Vec<CheckIdentity>, D::Error> {
    let mut checks = Vec::<CheckIdentity>::deserialize(saved)?;
    for check in &mut checks {
        if check.issuer == "status:github" {
            check.issuer = "unknown".to_owned();
        }
    }
    Ok(checks)
}

/// A failure that a later result ended.
struct EndedFailure {
    fingerprint: String,
    commit: String,
}

/// Where a result comes from, and whether `failing` includes the checks behind its fingerprint.
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Evidence {
    Recorded,
    /// Saved by an older release, with its failed checks found since. Holds the passes saved with
    /// it that may have ended it, until each one shows a result.
    Found {
        unjudged: Vec<String>,
    },
    /// Saved by an older release without its failed checks. Holds the checks already searched.
    Missing(Vec<CheckIdentity>),
}

impl Default for Evidence {
    fn default() -> Self {
        Self::Missing(Vec::new())
    }
}

impl TerminalHealth {
    fn is_recovered_by(&self, pass: &WatchCommit) -> bool {
        !matches!(self.evidence, Evidence::Missing(_)) && proves_recovery(pass, &self.failing)
    }

    fn end_failure(&mut self) -> Option<String> {
        self.failing.clear();
        self.fingerprint.take()
    }
}

/// Adds the checks that `known` lacks, and returns whether there were any.
fn add_checks(known: &mut Vec<CheckIdentity>, checks: Vec<CheckIdentity>) -> bool {
    let before = known.len();
    for check in checks {
        if !known.contains(&check) {
            known.push(check);
        }
    }
    known.len() > before
}

pub(super) struct HealthObservation {
    commits: Vec<WatchCommit>,
    policy: HealthPolicy,
    source_policy: CheckPolicy,
}

impl HealthObservation {
    pub(super) fn new(
        commits: Vec<MainCommit>,
        config: &ForemanConfig,
        release: Option<&ReleaseSource>,
    ) -> Self {
        let policy = health_policy(config, release);
        Self {
            source_policy: CheckPolicy {
                checks: policy.checks.clone(),
                strict: policy.strict,
            },
            policy,
            commits: commits
                .into_iter()
                .map(|c| WatchCommit {
                    oid: c.oid,
                    checks: c
                        .checks
                        .into_iter()
                        .map(|ck| WatchCheck {
                            app_id: None,
                            name: ck.name,
                            state: ck.state,
                            issuer: ck.issuer,
                            run: ck.run,
                            job: ck.job,
                            url: ck.url,
                        })
                        .collect(),
                    pr: None,
                })
                .collect(),
        }
    }

    pub(super) fn reconcile(
        self,
        previous: Option<HealthState>,
        pulls: &PullState,
        signal: &mut Signals<'_>,
    ) -> (HealthState, Vec<String>) {
        let seeded = previous.is_some();
        let mut state = previous.unwrap_or_default();
        let mut notices = self.complete_saved_failures(signal.repo, &mut state);
        let (mut source, mut release) = self.series(&mut state);
        let associations = pulls.merge_lookup();
        for (index, commit) in self.commits.iter().enumerate().rev() {
            let window = &self.commits[index..];
            let health = main_health(signal.repo, window, &self.policy);
            let pr = associations.get(commit.oid.as_str()).copied();
            let decided = |completed: &LastCompletedHealth| completed.commit == commit.oid;
            if let Some(mut completed) = health.last_completed.filter(decided)
                && source.settle(window, &mut completed)
                && seeded
            {
                signal.events.push(source_event(signal, completed, pr));
            }
            if let Some(mut completed) = health
                .release
                .and_then(|r| r.last_completed)
                .filter(decided)
                && let Some(release) = &mut release
                && release.settle(window, &mut completed)
                && seeded
            {
                signal.events.push(release_event(signal, completed, pr));
            }
        }
        for series in iter::once(source).chain(release) {
            notices.extend(series.advisory_notices(signal.repo));
        }
        state.remember(self.commits.into_iter().map(|commit| commit.oid));
        (state, notices)
    }

    /// Finds the failed checks of failures that an older release saved without them, and ends those
    /// whose recovery it had announced. Returns the founder notices of the ended failures.
    pub(super) fn complete_saved_failures(
        &self,
        repo: &str,
        state: &mut HealthState,
    ) -> Vec<String> {
        let (source, release) = self.series(state);
        let mut notices = Vec::new();
        for mut series in iter::once(source).chain(release) {
            series.find_failed_checks(repo, &self.commits);
            series.end_failures_announced_as_recovered(&self.commits);
            notices.extend(series.advisory_notices(repo));
        }
        notices
    }

    fn series<'a>(&'a self, state: &'a mut HealthState) -> (Series<'a>, Option<Series<'a>>) {
        let source = Series {
            history: &mut state.source,
            policy: &self.source_policy,
            lifecycle: Lifecycle::Source,
            ended: Vec::new(),
        };
        let release = self.policy.release.as_ref().map(|release| Series {
            history: &mut state.release,
            policy: &release.checks,
            lifecycle: Lifecycle::Release {
                policy: &self.policy,
                deciding: deciding_release(&self.commits, &self.policy).map(|c| c.oid.as_str()),
            },
            ended: Vec::new(),
        });
        (source, release)
    }
}

impl HealthState {
    fn remember(&mut self, window: impl Iterator<Item = String>) {
        let known = mem::take(&mut self.commits);
        let unlisted = self.source.keys().chain(self.release.keys()).cloned();
        let mut seen = BTreeSet::new();
        self.commits = window
            .chain(known)
            .chain(unlisted)
            .filter(|oid| seen.insert(oid.clone()))
            .take(REMEMBERED_COMMITS)
            .collect();
        let kept: BTreeSet<_> = self.commits.iter().collect();
        self.source.retain(|oid, _| kept.contains(oid));
        self.release.retain(|oid, _| kept.contains(oid));
    }
}

enum Lifecycle<'a> {
    Source,
    Release {
        policy: &'a HealthPolicy,
        deciding: Option<&'a str>,
    },
}

struct Series<'a> {
    history: &'a mut HealthHistory,
    policy: &'a CheckPolicy,
    lifecycle: Lifecycle<'a>,
    ended: Vec<EndedFailure>,
}

impl Series<'_> {
    /// Records the result of the newest commit in `window`, and returns whether to announce it.
    /// Commits must be settled oldest first.
    fn settle(&mut self, window: &[WatchCommit], completed: &mut LastCompletedHealth) -> bool {
        let commit = &window[0];
        let known = self.history.get(&commit.oid).map(|old| old.status);
        let repeated = known == Some(completed.status);
        if completed.status == CompletedHealthStatus::Failed {
            let failing = self.failing_checks(commit);
            if !repeated {
                let incident = completed.incident.as_ref();
                let fingerprint = incident.map(|i| i.fingerprint.clone());
                self.record(commit, completed.status, fingerprint, failing);
            } else if let Some(open) = self.open_failure(&commit.oid) {
                add_checks(&mut open.failing, failing);
            }
            return !repeated;
        }
        let own = self.open_failure(&commit.oid);
        if own.is_some_and(|open| !open.is_recovered_by(commit)) {
            return false;
        }
        let reach = match self.lifecycle {
            Lifecycle::Source if repeated => &window[..1],
            Lifecycle::Release { deciding, .. } if deciding != Some(&commit.oid) => &[],
            _ => window,
        };
        let ended = self.end_failures(commit, reach);
        completed.recovered = ended.first().map(|newest| newest.fingerprint.clone());
        self.ended.extend(ended);
        if !repeated && self.open_failure(&commit.oid).is_none() {
            self.record(commit, completed.status, None, Vec::new());
        }
        completed.recovered.is_some()
            || (known.is_none() && matches!(self.lifecycle, Lifecycle::Source))
    }

    fn record(
        &mut self,
        commit: &WatchCommit,
        status: CompletedHealthStatus,
        fingerprint: Option<String>,
        failing: Vec<CheckIdentity>,
    ) {
        let result = TerminalHealth {
            status,
            fingerprint,
            failing,
            evidence: Evidence::Recorded,
        };
        self.history.insert(commit.oid.clone(), result);
    }

    /// Only a set of reported checks that reproduces the saved fingerprint counts. Without one, the
    /// failure stays open, and is searched again once a poll reports a new check.
    fn find_failed_checks(&mut self, repo: &str, commits: &[WatchCommit]) {
        let reported = reported_identities(commits, self.policy);
        let saved_passes = self.saved_passes();
        for commit in commits {
            let failing = self.failing_checks(commit);
            let Some(open) = self.open_failure(&commit.oid) else {
                continue;
            };
            let Evidence::Missing(searched) = &mut open.evidence else {
                continue;
            };
            let matches = |checks: &[CheckIdentity]| {
                let fingerprint = incident_fingerprint(repo, &commit.oid, checks);
                open.fingerprint.as_ref() == Some(&fingerprint)
            };
            let has_new_checks = add_checks(searched, reported.clone());
            let found = if matches(&failing) {
                Some(failing.clone())
            } else if has_new_checks {
                find_check_set(searched, matches)
            } else {
                None
            };
            add_checks(&mut open.failing, failing);
            if let Some(checks) = found {
                add_checks(&mut open.failing, checks);
                open.evidence = Evidence::Found {
                    unjudged: saved_passes.clone(),
                };
            }
        }
    }

    fn saved_passes(&self) -> Vec<String> {
        let is_saved_pass = |known: &TerminalHealth| {
            known.status == CompletedHealthStatus::Passed && known.evidence != Evidence::Recorded
        };
        let saved = self
            .history
            .iter()
            .filter(|(_, known)| is_saved_pass(known));
        saved.map(|(oid, _)| oid.clone()).collect()
    }

    /// An older release announced a recovery whenever one of its passes proved it. A pass that is
    /// being rerun, or is not in the window, shows what it had proved only once it passes again.
    fn end_failures_announced_as_recovered(&mut self, commits: &[WatchCommit]) {
        let saved_passes = self.saved_passes();
        for (index, commit) in commits.iter().enumerate() {
            let newer = commits[..index].iter();
            let passes: Vec<_> = newer
                .filter(|pass| self.classify(pass).status == CommitHealthStatus::Passed)
                .collect();
            let Some(open) = self.open_failure(&commit.oid) else {
                continue;
            };
            let Evidence::Found { unjudged } = &mut open.evidence else {
                continue;
            };
            unjudged.retain(|oid| saved_passes.contains(oid));
            let mut judged = passes.iter().filter(|pass| unjudged.contains(&pass.oid));
            if judged.any(|pass| proves_recovery(pass, &open.failing)) {
                let fingerprint = open.end_failure();
                self.ended
                    .extend(fingerprint.map(|fingerprint| EndedFailure {
                        fingerprint,
                        commit: commit.oid.clone(),
                    }));
            } else {
                unjudged.retain(|oid| passes.iter().all(|pass| &pass.oid != oid));
            }
        }
    }

    fn classify(&self, commit: &WatchCommit) -> Classification {
        match self.lifecycle {
            Lifecycle::Source => classify_commit(commit, self.policy),
            Lifecycle::Release { policy, .. } => classify_release(commit, policy),
        }
    }

    fn failing_checks(&self, commit: &WatchCommit) -> Vec<CheckIdentity> {
        let result = self.classify(commit);
        if result.status != CommitHealthStatus::Failed {
            return Vec::new();
        }
        result.failing.iter().map(Into::into).collect()
    }

    fn open_failure(&mut self, oid: &str) -> Option<&mut TerminalHealth> {
        self.history.get_mut(oid).filter(|known| {
            known.status == CompletedHealthStatus::Failed && known.fingerprint.is_some()
        })
    }

    /// Ends the failures in `reach` that `pass` proves recovered, and returns them newest first.
    fn end_failures(&mut self, pass: &WatchCommit, reach: &[WatchCommit]) -> Vec<EndedFailure> {
        reach
            .iter()
            .filter_map(|commit| {
                let open = self.open_failure(&commit.oid)?;
                let fingerprint = open.is_recovered_by(pass).then(|| open.end_failure())??;
                Some(EndedFailure {
                    fingerprint,
                    commit: commit.oid.clone(),
                })
            })
            .collect()
    }

    /// Only a main CI failure can lack a fingerprint in its event and be recorded by commit alone.
    fn advisory_notices(self, repo: &str) -> Vec<String> {
        let by_commit = matches!(self.lifecycle, Lifecycle::Source);
        let mut notices = Vec::new();
        for EndedFailure {
            fingerprint,
            commit,
        } in &self.ended
        {
            let (subject, head) = (Some(fingerprint.as_str()), Some(commit.as_str()));
            notices.push(DaemonCore::main_ci_advisory_id(repo, None, subject));
            notices.push(DaemonCore::main_ci_advisory_id(repo, head, subject));
            if by_commit {
                notices.push(DaemonCore::main_ci_advisory_id(repo, head, None));
            }
        }
        notices
    }
}

fn reported_identities(commits: &[WatchCommit], policy: &CheckPolicy) -> Vec<CheckIdentity> {
    let mut identities = Vec::new();
    for check in commits.iter().flat_map(|c| reported_checks(c, policy)) {
        let identity = check.into();
        if !identities.contains(&identity) {
            identities.push(identity);
        }
    }
    identities
}

/// Tries sets of `checks` and their complements, so it finds the smallest and largest sets first.
fn find_check_set(
    checks: &[CheckIdentity],
    matches: impl Fn(&[CheckIdentity]) -> bool,
) -> Option<Vec<CheckIdentity>> {
    let limit = MAX_CHECKS_COMPARED / checks.len().max(1);
    let mut candidates = VecDeque::from([Vec::new()]);
    for _ in 0..limit {
        let candidate = candidates
            .pop_front()
            .filter(|candidate| candidate.len() <= checks.len() / 2)?;
        let mut set = Vec::new();
        let mut complement = Vec::new();
        for (index, check) in checks.iter().enumerate() {
            let side = if candidate.contains(&index) {
                &mut set
            } else {
                &mut complement
            };
            side.push(check.clone());
        }
        if let Some(found) = [set, complement].into_iter().find(|set| matches(set)) {
            return Some(found);
        }
        let after_last = candidate.last().map_or(0, |last| last + 1);
        let larger =
            (after_last..checks.len()).map(|next| [candidate.as_slice(), &[next]].concat());
        let room = limit.saturating_sub(candidates.len());
        candidates.extend(larger.take(room));
    }
    None
}

fn source_event(
    signal: &Signals<'_>,
    completed: LastCompletedHealth,
    pr: Option<u64>,
) -> WatchEvent {
    let status = match completed.status {
        CompletedHealthStatus::Passed => HealthStatus::Passed,
        CompletedHealthStatus::Failed => HealthStatus::Failed {
            kind: completed.kind,
            detail: completed
                .incident
                .as_ref()
                .map_or_else(String::new, |incident| {
                    incident
                        .checks
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                }),
        },
    };
    WatchEvent::HealthChanged {
        repo: signal.repo.to_owned(),
        status,
        commit: completed.commit,
        pr,
        kind: completed.kind,
        recovered: completed.recovered,
        incident: completed
            .incident
            .map(|incident| Box::new(incident_summary(incident))),
        ts_unix: signal.now,
    }
}

fn release_event(
    signal: &Signals<'_>,
    completed: LastCompletedHealth,
    pr: Option<u64>,
) -> WatchEvent {
    let status = match completed.status {
        CompletedHealthStatus::Passed => ReleaseLifecycleState::Passed,
        CompletedHealthStatus::Failed => ReleaseLifecycleState::Failed,
    };
    WatchEvent::ReleaseChanged {
        repo: signal.repo.to_owned(),
        status,
        commit: completed.commit,
        pr,
        kind: completed.kind,
        recovered: completed.recovered,
        incident: completed
            .incident
            .map(|incident| Box::new(incident_summary(incident))),
        ts_unix: signal.now,
    }
}

fn incident_summary(incident: Incident) -> HealthIncidentSummary {
    HealthIncidentSummary {
        fingerprint: incident.fingerprint,
        repo: incident.repo,
        commit: incident.commit,
        kind: incident.kind,
        checks: incident
            .checks
            .into_iter()
            .map(|c| HealthIncidentCheck {
                name: c.name,
                issuer: c.issuer,
                state: c.state,
                run: c.run,
                job: c.job,
                url: c.url,
            })
            .collect(),
        truncated: incident.truncated,
    }
}
