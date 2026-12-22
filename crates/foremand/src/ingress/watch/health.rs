use std::collections::{BTreeMap, BTreeSet};

use foreman_contract::config::ForemanConfig;
use foreman_contract::health::{
    CheckPolicy, CommitHealthStatus, CompletedHealthStatus, HealthPolicy, Incident,
    LastCompletedHealth, WatchCheck, WatchCommit, classify_commit, classify_release, health_policy,
    main_health,
};
use foreman_contract::snapshot::MainCommit;
use foreman_protocol::events::{HealthIncidentCheck, HealthIncidentSummary};
use foreman_protocol::{HealthStatus, ReleaseLifecycleState, WatchEvent};
use serde::{Deserialize, Serialize};

use super::Signals;
use super::pulls::PullState;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct HealthState {
    source: HealthHistory,
    release: HealthHistory,
}

type HealthHistory = BTreeMap<String, TerminalHealth>;

#[derive(Deserialize, Serialize)]
struct TerminalHealth {
    status: CompletedHealthStatus,
    #[serde(default)]
    fingerprint: Option<String>,
}

pub(super) struct HealthObservation {
    commits: Vec<WatchCommit>,
    policy: HealthPolicy,
}

impl HealthObservation {
    pub(super) fn new(commits: Vec<MainCommit>, config: &ForemanConfig) -> Self {
        Self {
            policy: health_policy(config, None),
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
                            run: None,
                            job: None,
                            url: None,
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
    ) -> HealthState {
        let seeded = previous.is_some();
        let mut state = previous.unwrap_or_default();
        let source_policy = CheckPolicy {
            checks: self.policy.checks.clone(),
            strict: self.policy.strict,
        };
        let associations = pulls.merge_lookup();
        for (index, commit) in self.commits.iter().enumerate().rev() {
            let source = changed(
                &state.source,
                commit,
                classify_commit(commit, &source_policy).status,
            );
            let release = changed(
                &state.release,
                commit,
                classify_release(commit, &self.policy).status,
            );
            if !source && !release {
                continue;
            }

            let health = main_health(signal.repo, &self.commits[index..], &self.policy);
            let pr = associations.get(commit.oid.as_str()).copied();
            if let Some(mut completed) = health.last_completed.filter(|_| source) {
                remember_health(&mut state.source, &mut completed);
                if seeded {
                    signal.events.push(source_event(signal, completed, pr));
                }
            }
            if let Some(mut completed) = health
                .release
                .and_then(|r| r.last_completed)
                .filter(|_| release)
            {
                remember_health(&mut state.release, &mut completed);
                if seeded {
                    signal.events.push(release_event(signal, completed, pr));
                }
            }
        }
        let window: BTreeSet<_> = self
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect();
        state.source.retain(|oid, _| window.contains(oid.as_str()));
        state.release.retain(|oid, _| window.contains(oid.as_str()));
        state
    }
}

fn changed(history: &HealthHistory, commit: &WatchCommit, status: CommitHealthStatus) -> bool {
    let terminal = match status {
        CommitHealthStatus::Passed => CompletedHealthStatus::Passed,
        CommitHealthStatus::Failed => CompletedHealthStatus::Failed,
        _ => return false,
    };
    history
        .get(&commit.oid)
        .is_none_or(|old| old.status != terminal)
}

fn remember_health(history: &mut HealthHistory, completed: &mut LastCompletedHealth) {
    let fingerprint = completed.incident.as_ref().map(|i| i.fingerprint.clone());
    let old = history.insert(
        completed.commit.clone(),
        TerminalHealth {
            status: completed.status,
            fingerprint,
        },
    );
    if completed.status == CompletedHealthStatus::Passed && completed.recovered.is_none() {
        completed.recovered = old.and_then(|before| before.fingerprint);
    }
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
