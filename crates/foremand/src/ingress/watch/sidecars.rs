use std::collections::{BTreeMap, BTreeSet, VecDeque};

use foreman_contract::snapshot::MainCommit;
use foreman_protocol::WatchEvent;
use foreman_store::sidecar::normalize_check_state;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::daemon::sidecar_events::{
    AssessmentTarget, ObservedSidecar, SidecarChange, SidecarObservation, SidecarObservations,
};

use super::{Signals, pulls::PullState};

const DEFAULT_BRANCH_QA_CONTEXT: &str = "Visual QA (default branch)";
const RECENT_DEFAULT_FEED_RESULTS: usize = 128;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct SidecarWatchState {
    diagnostic: Option<BTreeSet<Uuid>>,
    qa: Option<BTreeSet<Uuid>>,
    default_qa: Option<BTreeMap<String, String>>,
    default_main_seeded: bool,
    default_feed_commits: VecDeque<String>,
}

impl SidecarWatchState {
    pub(super) fn reconcile(
        mut self,
        feeds: SidecarObservations,
        main: Option<Vec<MainCommit>>,
        pulls: &PullState,
        signal: &mut Signals<'_>,
    ) -> Self {
        if let Some(entries) = feeds.diagnostic {
            self.diagnostic = Some(diff_feed(
                &entries,
                self.diagnostic.as_ref(),
                signal,
                diagnostic_events,
            ));
        }
        if main.is_some() || feeds.qa.is_some() {
            let default = self.default_qa.get_or_insert_with(BTreeMap::new);
            if let Some(main) = main {
                default_qa(
                    &main,
                    pulls,
                    default,
                    &self.default_feed_commits,
                    self.default_main_seeded.then_some(&mut *signal),
                );
                self.default_main_seeded = true;
            }
            if let Some(entries) = feeds.qa {
                self.qa = Some(reconcile_qa(
                    &entries,
                    self.qa.as_ref(),
                    default,
                    &mut self.default_feed_commits,
                    signal,
                ));
            }
        }
        self
    }
}

fn reconcile_qa(
    entries: &[ObservedSidecar],
    previous: Option<&BTreeSet<Uuid>>,
    default: &mut BTreeMap<String, String>,
    recent: &mut VecDeque<String>,
    signal: &mut Signals<'_>,
) -> BTreeSet<Uuid> {
    let mut next = BTreeSet::new();
    for entry in entries {
        let obs = &entry.observation;
        if !next.insert(obs.id)
            || !previous.map_or(entry.launched_here, |seen| !seen.contains(&obs.id))
        {
            continue;
        }
        match entry.target {
            AssessmentTarget::Pull => qa_events(obs, signal),
            AssessmentTarget::DefaultBranch => {
                if let Some(state) = default_assessment_state(&obs.change) {
                    if let Some(index) = recent.iter().position(|sha| *sha == obs.head_sha) {
                        recent.remove(index);
                    }
                    if recent.len() == RECENT_DEFAULT_FEED_RESULTS {
                        recent.pop_front();
                    }
                    recent.push_back(obs.head_sha.clone());
                    default_result(
                        default,
                        (&obs.head_sha, obs.pr),
                        state,
                        Some((signal, obs.ts_unix)),
                    );
                }
            }
        }
    }
    next
}

fn default_assessment_state(change: &SidecarChange) -> Option<&'static str> {
    match change {
        SidecarChange::Result {
            status,
            reason: None,
        } => match status.as_str() {
            "passed" => Some("SUCCESS"),
            "failed" => Some("FAILURE"),
            "inconclusive" => Some("NEUTRAL"),
            _ => None,
        },
        SidecarChange::Held {
            status: Some(status),
            reason,
        } if status == "blocked" && reason == "qa_verdict_blocked" => Some("ACTION_REQUIRED"),
        _ => None,
    }
}

fn diff_feed(
    entries: &[ObservedSidecar],
    previous: Option<&BTreeSet<Uuid>>,
    signal: &mut Signals<'_>,
    emit: fn(&SidecarObservation, &mut Signals<'_>),
) -> BTreeSet<Uuid> {
    let mut next = BTreeSet::new();
    for entry in entries {
        let obs = &entry.observation;
        if next.insert(obs.id)
            && previous.map_or(entry.launched_here, |seen| !seen.contains(&obs.id))
        {
            emit(obs, signal);
        }
    }
    next
}

fn diagnostic_events(entry: &SidecarObservation, signal: &mut Signals<'_>) {
    let repo = signal.repo.to_owned();
    let (pr_number, head_sha, ts_unix) = (entry.pr, entry.head_sha.clone(), entry.ts_unix);
    let event = match &entry.change {
        SidecarChange::Started { pid } if *pid > 0 => WatchEvent::PrCheckStarted {
            repo,
            pr_number,
            head_sha,
            pid: *pid,
            ts_unix,
        },
        SidecarChange::Held { reason, .. } => WatchEvent::PrCheckHeld {
            repo,
            pr_number,
            head_sha,
            reason: reason.clone(),
            ts_unix,
        },
        _ => return,
    };
    signal.events.push(event);
}

fn qa_events(entry: &SidecarObservation, signal: &mut Signals<'_>) {
    let repo = signal.repo.to_owned();
    let (pr_number, head_sha, ts_unix) = (entry.pr, entry.head_sha.clone(), entry.ts_unix);
    match &entry.change {
        SidecarChange::Started { pid } if *pid > 0 => {
            signal.events.push(WatchEvent::VisualQaStarted {
                repo,
                pr_number,
                head_sha,
                pid: *pid,
                ts_unix,
            })
        }
        SidecarChange::Held { reason, status } => {
            signal.events.push(WatchEvent::VisualQaHeld {
                repo,
                pr_number,
                head_sha,
                reason: reason.clone(),
                ts_unix,
            });
            if let Some(status) = status {
                qa_result(entry, status, Some(reason.clone()), signal);
            }
        }
        SidecarChange::Result { status, reason } => {
            qa_result(entry, status, reason.clone(), signal)
        }
        SidecarChange::Gate {
            conclusion,
            reasons,
        } if matches!(conclusion.as_str(), "failure" | "action_required") => {
            signal.events.push(WatchEvent::AcceptanceGateHeld {
                repo,
                pr_number,
                head_sha,
                conclusion: conclusion.clone(),
                reasons: reasons.clone(),
                ts_unix,
            });
        }
        _ => (),
    }
}

fn qa_result(
    entry: &SidecarObservation,
    status: &str,
    reason: Option<String>,
    signal: &mut Signals<'_>,
) {
    if status != "resource_waiting" {
        signal.events.push(WatchEvent::VisualQaResult {
            repo: signal.repo.to_owned(),
            pr_number: entry.pr,
            head_sha: entry.head_sha.clone(),
            status: status.to_owned(),
            reason,
            ts_unix: entry.ts_unix,
        });
    }
}

fn default_qa(
    main: &[MainCommit],
    pulls: &PullState,
    previous: &mut BTreeMap<String, String>,
    recent: &VecDeque<String>,
    mut signal: Option<&mut Signals<'_>>,
) {
    let associations = pulls.merge_lookup();
    for commit in main.iter().rev() {
        let Some(&pr) = associations.get(commit.oid.as_str()).filter(|&&pr| pr > 0) else {
            continue;
        };
        let Some(check) = commit
            .checks
            .iter()
            .find(|check| check.name == DEFAULT_BRANCH_QA_CONTEXT)
        else {
            continue;
        };
        let event = signal.as_deref_mut().map(|signal| {
            let now = signal.now;
            (signal, now)
        });
        default_result(
            previous,
            (&commit.oid, pr),
            &normalize_check_state(&check.state),
            event,
        );
    }
    previous.retain(|sha, _| {
        recent.contains(sha)
            || associations.contains_key(sha.as_str())
            || main.iter().any(|commit| &commit.oid == sha)
    });
}

fn default_result(
    previous: &mut BTreeMap<String, String>,
    (commit, pr): (&str, u64),
    state: &str,
    event: Option<(&mut Signals<'_>, i64)>,
) {
    let status = match state {
        "SUCCESS" => "passed",
        "FAILURE" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE" | "ERROR" => "failed",
        "ACTION_REQUIRED" => "held",
        "NEUTRAL" | "SKIPPED" => "inconclusive",
        _ => return,
    };
    if previous.get(commit).is_some_and(|old| old == status) {
        return;
    }
    previous.insert(commit.to_owned(), status.to_owned());
    let Some((signal, ts_unix)) = event else {
        return;
    };
    signal.events.push(WatchEvent::VisualDefaultResult {
        repo: signal.repo.to_owned(),
        commit: commit.to_owned(),
        pr,
        status: status.to_owned(),
        scenarios: Vec::new(),
        run_id: format!("{commit}:{DEFAULT_BRANCH_QA_CONTEXT}"),
        reason: (status != "passed").then(|| state.to_owned()),
        ts_unix,
    });
}

#[cfg(test)]
mod tests {
    use foreman_contract::snapshot::SnapshotCheck;
    use serde_json::json;

    use super::*;

    fn main_check(head: &str) -> Vec<MainCommit> {
        vec![MainCommit {
            oid: head.to_owned(),
            checks: vec![SnapshotCheck {
                name: DEFAULT_BRANCH_QA_CONTEXT.to_owned(),
                state: "SUCCESS".to_owned(),
                ..SnapshotCheck::default()
            }],
        }]
    }

    fn merged(head: &str) -> PullState {
        serde_json::from_value(json!({"open": {}, "closed": {}, "merged": {"7": {"sha": head}}}))
            .unwrap()
    }

    #[test]
    fn first_main_snapshot_seeds_silently_after_qa_feed() {
        let head = "b".repeat(40);
        let mut events = Vec::new();
        let signal = &mut Signals {
            repo: "acme/app",
            now: 10,
            events: &mut events,
        };
        let seeded_feed = SidecarWatchState::default().reconcile(
            SidecarObservations {
                qa: Some(Vec::new()),
                ..Default::default()
            },
            None,
            &PullState::default(),
            signal,
        );
        let _ = seeded_feed.reconcile(
            SidecarObservations::default(),
            Some(main_check(&head)),
            &merged(&head),
            signal,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn default_feed_result_is_retained_until_the_merge_appears_in_main() {
        let head = "b".repeat(40);
        let old_head = "a".repeat(40);
        let mut events = Vec::new();
        let signal = &mut Signals {
            repo: "acme/app",
            now: 10,
            events: &mut events,
        };
        let before_merge = || Some(main_check(&old_head));
        let state = SidecarWatchState::default().reconcile(
            SidecarObservations::default(),
            before_merge(),
            &merged(&old_head),
            signal,
        );
        let mut feed: ObservedSidecar = serde_json::from_value(json!({
            "repo": "acme/app", "pr": 7, "head_sha": head, "ts_unix": 11,
            "id": Uuid::from_u128(1), "target": "default_branch", "state": "result", "status": "passed",
        })).unwrap();
        feed.launched_here = true;
        let feed_won = state.reconcile(
            SidecarObservations {
                qa: Some(vec![feed]),
                ..Default::default()
            },
            before_merge(),
            &merged(&old_head),
            signal,
        );
        let pr_not_ingested = feed_won.reconcile(
            SidecarObservations::default(),
            before_merge(),
            &merged(&old_head),
            signal,
        );
        let _ = pr_not_ingested.reconcile(
            SidecarObservations::default(),
            Some(main_check(&head)),
            &merged(&head),
            signal,
        );
        assert!(
            matches!(events.as_slice(), [WatchEvent::VisualDefaultResult { commit, pr: 7, ts_unix: 11, .. }]
            if commit == &head),
            "{events:?}"
        );
    }
}
