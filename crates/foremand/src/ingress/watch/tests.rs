use std::sync::Arc;

use foreman_contract::config::ForemanConfig;
use foreman_contract::goal::{Expression, Goal, GoalInput};
use foreman_contract::health::{CheckIdentity, incident_fingerprint};
use foreman_contract::planner::GoalOutcome;
use foreman_contract::planner::state::DerivedState;
use foreman_contract::pr_attention::PrAttentionDetail;
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_protocol::tracker::{PrReadyAction, PrReadyParams};
use foreman_protocol::{HealthStatus, LaneState, ReleaseLifecycleState, RpcPayload};
use foreman_runtime::BoxFuture;
use foreman_store::test_support::{TempStore, make_issue, make_pull, make_repo, starting_lane};
use foreman_store::{IssueRecord, LaneRecord, PullRecord};
use foreman_test_support::{AtomicClock, rpc_call, rpc_ok};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

use super::health::REMEMBERED_COMMITS;
use super::*;
use crate::core::pr_only::FOUNDER_HAND_BACK;
use crate::ingress::engine::{CheckSnapshot, PrHydrationUpdate, VerificationResult};
use crate::ingress::{MergePlanDecision, MergePlanEvaluator, MergePlanRequest};
use crate::snapshot_builder::RelationCompleteness;
use crate::test_support::{
    MockPull, MockTrackerClient, REVIEWER_APP_ID, RecordedCall, TEST_BASE_UNIX,
    complete_repo_catalog, seed_repo_catalog, test_daemon_config,
};
use crate::tracker_ops::handle_pr_ready;
use crate::{ForemandBuilder, ForemandDaemon, InMemoryBrokerClient, ReconcileAction};

#[test]
fn refinable_changed_tracks_actionable_payload_and_idle_transition() {
    let busy = |count| WorkState {
        refinable: [1, 2].into(),
        refinement: RefinementPlan {
            count,
            candidates: vec![1],
        },
        idle: false,
        ..WorkState::default()
    };
    for (case, old, current, expected) in [
        ("count alone", busy(3), busy(2), false),
        ("became actionable", busy(0), busy(1), true),
        (
            "changed candidates",
            busy(3),
            WorkState {
                refinement: RefinementPlan {
                    count: 3,
                    candidates: vec![2],
                },
                ..busy(3)
            },
            true,
        ),
        (
            "changed refinable issues",
            busy(3),
            WorkState {
                refinable: [1, 2, 3].into(),
                ..busy(3)
            },
            true,
        ),
        (
            "became idle",
            busy(3),
            WorkState {
                idle: true,
                ..busy(3)
            },
            true,
        ),
    ] {
        let mut events = Vec::new();
        current.diff(
            &old,
            &mut Signals {
                repo: "org/repo",
                now: 1_700_000_000,
                events: &mut events,
            },
        );
        assert_eq!(events.len(), usize::from(expected), "{case}: {events:?}");
        if expected {
            assert!(matches!(
                &events[0],
                WatchEvent::RefinableChanged { issues, candidates, .. }
                    if issues.iter().copied().eq(current.refinable.iter().copied())
                        && candidates == &current.refinement.candidates
            ));
        }
    }
}

#[test]
fn persisted_watch_state_keeps_recent_health_and_retained_pull_history() {
    let mut commits: Vec<_> = (1..REMEMBERED_COMMITS).map(|n| n.to_string()).collect();
    commits.insert(0, "aged-out".to_owned());
    commits[REMEMBERED_COMMITS - 1] = "oldest".to_owned();
    let old: RepoWatchState = serde_json::from_value(json!({
        "pulls": {
            "open": {},
            "merged": {
                "3": { "sha": "aged-out" },
                "4": { "sha": "in-window" },
                "5": { "sha": "aged-out" }
            },
            "closed": { "6": "head" }
        },
        "gates": {},
        "health": {
            "commits": commits,
            "source": {
                "oldest": { "status": "passed" },
                "aged-out": { "status": "failed" },
                "in-window": { "status": "passed" }
            },
            "release": {
                "oldest": { "status": "passed" },
                "aged-out": { "status": "passed" },
                "in-window": { "status": "failed", "fingerprint": "failure" }
            }
        }
    }))
    .unwrap();
    let config =
        parse_config("contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n").unwrap();
    let observed = Observation {
        repo: "org/repo".to_owned(),
        now: 1_700_000_000,
        pulls: PullState::default(),
        pull_numbers: [5].into(),
        main_commit_window: ["in-window".to_owned()].into(),
        gates: IssueGates::new(),
        work: None,
        health: Some(HealthObservation::new(
            vec![MainCommit {
                oid: "in-window".into(),
                checks: Vec::new(),
            }],
            &config,
            None,
        )),
        attention: None,
        disarmed_limit: None,
        sidecars: SidecarObservations::default(),
        open_pulls: OpenPulls::default(),
        default_qa: None,
        closing: ClosingEvidence::default(),
    };
    let next = observed.reconcile(Some(old));
    assert!(next.events.is_empty());
    let saved = serde_json::to_value(next.state).unwrap();
    for series in ["source", "release"] {
        let known = saved["health"][series].as_object().unwrap();
        assert_eq!(
            known.keys().map(String::as_str).collect::<Vec<_>>(),
            ["aged-out", "in-window"]
        );
    }
    let merged = saved["pulls"]["merged"].as_object().unwrap();
    assert_eq!(
        merged.keys().map(String::as_str).collect::<Vec<_>>(),
        ["4", "5"]
    );
    assert_eq!(saved["pulls"]["closed"], json!({}));
}

const UPGRADED: &str = "Org/Repo";

/// Commits, newest first, each with its `name@issuer:STATE` checks.
type Rows = &'static [(&'static str, &'static str)];

fn upgraded_health(rows: Rows, config: &ForemanConfig) -> HealthObservation {
    let check = |check: &str| {
        let (name, rest) = check.split_once('@').unwrap();
        let (issuer, state) = rest.split_once(':').unwrap();
        SnapshotCheck {
            name: name.into(),
            state: state.into(),
            issuer: Some(issuer.into()),
            ..SnapshotCheck::default()
        }
    };
    let commits = rows.iter().map(|(oid, checks)| MainCommit {
        oid: (*oid).into(),
        checks: checks.split_whitespace().map(check).collect(),
    });
    HealthObservation::new(commits.collect(), config, None)
}

/// Commit `a`'s failure as an older release saved it.
fn failed(checks: &[&str]) -> serde_json::Value {
    failed_on("a", checks)
}

fn failed_on(commit: &str, checks: &[&str]) -> serde_json::Value {
    let identity = |check: &&str| {
        let (name, issuer) = check.split_once('@').unwrap();
        CheckIdentity {
            name: name.into(),
            issuer: issuer.into(),
        }
    };
    let checks: Vec<_> = checks.iter().map(identity).collect();
    json!({ "status": "failed", "fingerprint": incident_fingerprint(UPGRADED, commit, &checks) })
}

fn restarted(state: &HealthState) -> HealthState {
    serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap()
}

fn announced_after_upgrade(
    config: &ForemanConfig,
    saved: serde_json::Value,
    stored: Option<Rows>,
    polls: &[Rows],
) -> Vec<String> {
    let mut state: HealthState = serde_json::from_value(saved).unwrap();
    if let Some(rows) = stored {
        upgraded_health(rows, config).complete_saved_failures(UPGRADED, &mut state);
        state = restarted(&state);
    }
    let mut events = Vec::new();
    for rows in polls {
        let mut signal = Signals {
            repo: UPGRADED,
            now: 1_700_000_000,
            events: &mut events,
        };
        let observed = upgraded_health(rows, config);
        let (next, _) = observed.reconcile(Some(state), &PullState::default(), &mut signal);
        state = restarted(&next);
    }
    let describe = |event: &WatchEvent| {
        let (series, commit, passed, recovered) = match event {
            WatchEvent::HealthChanged {
                status,
                commit,
                recovered,
                ..
            } => ("health", commit, *status == HealthStatus::Passed, recovered),
            WatchEvent::ReleaseChanged {
                status,
                commit,
                recovered,
                ..
            } => {
                let passed = *status == ReleaseLifecycleState::Passed;
                ("release", commit, passed, recovered)
            }
            other => panic!("{other:?}"),
        };
        let result = if passed { "passed" } else { "failed" };
        let ends = if recovered.is_some() {
            ", recovers"
        } else {
            ""
        };
        format!("{series} {commit} {result}{ends}")
    };
    events.iter().map(describe).collect()
}

#[test]
fn a_baseline_saved_before_failed_checks_were_recorded_announces_only_new_results() {
    const JOBS: [&str; 13] = [
        "j1@one", "j2@one", "j3@one", "j4@one", "j5@one", "j6@one", "j7@one", "j8@one", "j9@one",
        "j10@one", "j11@one", "j12@one", "j13@one",
    ];
    const ALL_JOBS_GREEN: &str = "j1@one:SUCCESS j2@one:SUCCESS j3@one:SUCCESS j4@one:SUCCESS \
        j5@one:SUCCESS j6@one:SUCCESS j7@one:SUCCESS j8@one:SUCCESS j9@one:SUCCESS \
        j10@one:SUCCESS j11@one:SUCCESS j12@one:SUCCESS j13@one:SUCCESS";
    const ALL_JOBS_RED: &str = "CI@one:SUCCESS j1@one:FAILURE j2@one:FAILURE j3@one:FAILURE \
        j4@one:FAILURE j5@one:FAILURE j6@one:FAILURE j7@one:FAILURE j8@one:FAILURE \
        j9@one:FAILURE j10@one:FAILURE j11@one:FAILURE j12@one:FAILURE j13@one:FAILURE";
    let config = parse_config(
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI, test, j1, j2, j3, j4, j5, j6, j7, j8, j9, j10, j11, j12, j13]\nrelease:\n  checks: [publish]\n  required_checks: [CI]\n",
    )
    .unwrap();
    let passed = json!({ "status": "passed" });
    let cases: Vec<(&str, _, &[Rows], &[&str])> = vec![
        (
            "an older release that fails only now",
            json!({ "source": { "a": passed, "b": passed }, "release": { "b": passed } }),
            &[&[
                ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                ("a", "CI@one:SUCCESS publish@one:FAILURE"),
            ]],
            &["release a failed", "release b passed, recovers"],
        ),
        (
            "a remembered pass had ended the failure before a rerun",
            json!({ "source": { "a": failed(&["CI@one"]), "b": passed } }),
            &[
                &[("b", "CI@one:SUCCESS"), ("a", "CI@one:FAILURE")],
                &[("b", "CI@one:SUCCESS"), ("a", "CI@one:SUCCESS")],
            ],
            &[],
        ),
        (
            "a remembered release had ended the failure before a later one",
            json!({
                "source": { "a": passed, "b": passed, "c": passed },
                "release": { "a": failed(&["publish@one"]), "b": passed }
            }),
            &[
                &[
                    ("c", "CI@one:SUCCESS publish@one:PENDING"),
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
                &[
                    ("c", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
            ],
            &[],
        ),
        (
            "another issuer succeeds, then the one that failed",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[
                &[("a", "CI@two:SUCCESS")],
                &[("a", "CI@two:SUCCESS CI@one:SUCCESS")],
            ],
            &["health a passed, recovers"],
        ),
        (
            "only another issuer succeeds",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[&[("a", "CI@two:SUCCESS")]],
            &[],
        ),
        (
            "the failed check succeeds next to a skipped one",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[&[("a", "CI@one:SUCCESS test@one:SKIPPED")]],
            &["health a passed, recovers"],
        ),
        (
            "the first poll shows no checks",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[&[("a", "")], &[("a", "CI@one:SUCCESS")]],
            &["health a passed, recovers"],
        ),
        (
            "one of two failed checks is skipped, then succeeds",
            json!({ "source": { "a": failed(&["CI@one", "test@one"]) } }),
            &[
                &[("a", "CI@one:SUCCESS test@one:SKIPPED")],
                &[("a", "CI@one:SUCCESS test@one:SUCCESS")],
            ],
            &["health a passed, recovers"],
        ),
        (
            "another check fails and succeeds before the first one is known",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[&[("a", "test@one:FAILURE")], &[("a", "test@one:SUCCESS")]],
            &[],
        ),
        (
            "another check fails before the first one is known, then is skipped",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[
                &[("a", "test@one:FAILURE")],
                &[("a", "CI@one:SUCCESS test@one:SKIPPED")],
            ],
            &[],
        ),
        (
            "both checks succeed after the first one was unknown",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[
                &[("a", "test@one:FAILURE")],
                &[("a", "CI@one:SUCCESS test@one:SUCCESS")],
            ],
            &["health a passed, recovers"],
        ),
        (
            "many failed checks are still failing",
            json!({ "source": { "a": failed(&JOBS) } }),
            &[
                &[("a", ALL_JOBS_RED)],
                &[("b", "CI@one:PENDING"), ("a", ALL_JOBS_GREEN)],
            ],
            &["health a passed, recovers"],
        ),
        (
            "many failed checks have all succeeded",
            json!({ "source": { "a": failed(&JOBS) } }),
            &[&[("a", ALL_JOBS_GREEN)]],
            &["health a passed, recovers"],
        ),
        (
            "a remembered release had ended the failure, but the first poll shows no release",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "a": failed(&["publish@one"]), "b": passed }
            }),
            &[
                &[("b", "CI@one:SUCCESS"), ("a", "CI@one:SUCCESS")],
                &[
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
            ],
            &[],
        ),
        (
            "a remembered release that ended the failure is rerun during the upgrade",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "a": failed(&["publish@one"]), "b": passed }
            }),
            &[
                &[
                    ("b", "CI@one:SUCCESS publish@one:PENDING"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
                &[
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
            ],
            &[],
        ),
        (
            "a remembered release shows the issuer that had ended the failure on a later poll",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "a": failed(&["publish@one"]), "b": passed }
            }),
            &[
                &[
                    ("b", "CI@one:SUCCESS publish@two:SUCCESS"),
                    ("a", "CI@one:SUCCESS"),
                ],
                &[
                    (
                        "b",
                        "CI@one:SUCCESS publish@two:SUCCESS publish@one:SUCCESS",
                    ),
                    ("a", "CI@one:SUCCESS"),
                ],
            ],
            &[],
        ),
        (
            "a new release shows the issuer that ends the failure on a later poll",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "a": failed(&["publish@one"]) }
            }),
            &[
                &[
                    ("b", "CI@one:SUCCESS publish@two:SUCCESS"),
                    ("a", "CI@one:SUCCESS"),
                ],
                &[
                    (
                        "b",
                        "CI@one:SUCCESS publish@two:SUCCESS publish@one:SUCCESS",
                    ),
                    ("a", "CI@one:SUCCESS"),
                ],
            ],
            &["release b passed, recovers"],
        ),
        (
            "a remembered release is rerun, and an older one fails only now",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "b": passed }
            }),
            &[
                &[
                    ("b", "CI@one:SUCCESS publish@one:PENDING"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
                &[
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS publish@one:FAILURE"),
                ],
            ],
            &["release a failed", "release b passed, recovers"],
        ),
        (
            "a new release ends the failure after a first poll without releases",
            json!({
                "source": { "a": passed, "b": passed },
                "release": { "a": failed(&["publish@one"]) }
            }),
            &[
                &[("b", "CI@one:SUCCESS"), ("a", "CI@one:SUCCESS")],
                &[
                    ("b", "CI@one:SUCCESS publish@one:SUCCESS"),
                    ("a", "CI@one:SUCCESS"),
                ],
            ],
            &["release b passed, recovers"],
        ),
        (
            "all but one of many checks had failed, and all have succeeded",
            json!({ "source": { "a": failed(&JOBS) } }),
            &[
                &[("b", "CI@one:SUCCESS"), ("a", ALL_JOBS_GREEN)],
                &[("b", "CI@one:SUCCESS"), ("a", ALL_JOBS_GREEN)],
            ],
            &["health a passed, recovers", "health b passed"],
        ),
        (
            "a remembered pass is unfinished again when a newer commit ends the failure",
            json!({ "source": { "a": failed(&["CI@one"]), "b": passed } }),
            &[
                &[
                    ("b", "CI@one:SUCCESS test@one:PENDING"),
                    ("a", "CI@one:FAILURE"),
                ],
                &[
                    ("c", "CI@one:SUCCESS test@one:SUCCESS"),
                    ("b", "CI@one:SUCCESS test@one:PENDING"),
                    ("a", "CI@one:FAILURE"),
                ],
            ],
            &["health c passed, recovers"],
        ),
        (
            "a newer commit shows which check failed",
            json!({ "source": { "a": failed(&["CI@one"]) } }),
            &[&[("b", "CI@one:SUCCESS test@one:SKIPPED"), ("a", "")]],
            &["health b passed, recovers"],
        ),
    ];
    for (case, saved, polls, expected) in cases {
        let announced = announced_after_upgrade(&config, saved, None, polls);
        assert_eq!(announced, expected, "{case}");
    }
}

#[test]
fn a_remembered_release_counts_only_for_what_it_proved_when_decided() {
    const FAILED: (&str, &str) = ("a", "CI@one:SUCCESS publish@one:FAILURE ship@one:SUCCESS");
    const SKIPPED: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SKIPPED ship@one:SUCCESS");
    const RERUNNING: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SUCCESS ship@one:PENDING");
    const PUBLISHING: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:PENDING ship@one:SUCCESS");
    const NOT_CHECKED: (&str, &str) = ("b", "CI@one:PENDING publish@one:SUCCESS ship@one:SUCCESS");
    const INCOMPLETE: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SUCCESS");
    const PASSED: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SUCCESS ship@one:SUCCESS");
    const SHIP_SKIPPED: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SUCCESS ship@one:SKIPPED");
    const SHIP_FAILED: (&str, &str) = ("b", "CI@one:SUCCESS publish@one:SUCCESS ship@one:FAILURE");
    const NEXT_SKIPPED: (&str, &str) = ("c", "CI@one:SUCCESS publish@one:SUCCESS ship@one:SKIPPED");
    const BLOCKED: (&str, &str) = ("a", "CI@one:FAILURE publish@one:PENDING ship@one:FAILURE");
    const UNKNOWN: (&str, &str) = ("z", "CI@one:SUCCESS");
    const NEXT: (&str, &str) = ("c", "CI@one:SUCCESS publish@one:SUCCESS ship@one:SUCCESS");
    let config = parse_config(
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nrelease:\n  checks: [publish, ship]\n",
    )
    .unwrap();
    let passed = json!({ "status": "passed" });
    let saved = json!({
        "source": { "a": passed, "b": passed },
        "release": { "a": failed(&["publish@one"]), "b": passed }
    });
    let next_recovers: &[&str] = &["health c passed", "release c passed, recovers"];
    /// Name, commits stored before the first sync, polls, and expected announcements.
    type Case<'a> = (&'a str, Option<Rows>, &'a [Rows], &'a [&'a str]);
    let cases: &[Case<'_>] = &[
        (
            "its rerun is unfinished",
            None,
            &[&[RERUNNING, FAILED], &[NEXT, RERUNNING, FAILED]],
            next_recovers,
        ),
        (
            "its rerun is unfinished in the stored commits",
            Some(&[RERUNNING, FAILED]),
            &[&[NEXT, RERUNNING, FAILED]],
            next_recovers,
        ),
        (
            "its prerequisites are unfinished",
            None,
            &[&[NOT_CHECKED, FAILED], &[NEXT, NOT_CHECKED, FAILED]],
            next_recovers,
        ),
        (
            "one of its checks has not reported",
            None,
            &[&[INCOMPLETE, FAILED], &[NEXT, INCOMPLETE, FAILED]],
            next_recovers,
        ),
        (
            "it had skipped the failed check, and its rerun succeeds",
            Some(&[SKIPPED, FAILED]),
            &[&[RERUNNING, FAILED], &[PASSED, FAILED]],
            &["release b passed, recovers"],
        ),
        (
            "its rerun finishes before the first decided poll",
            Some(&[RERUNNING, FAILED]),
            &[
                &[RERUNNING, FAILED],
                &[PASSED, FAILED],
                &[NEXT, PASSED, FAILED],
            ],
            &["health c passed"],
        ),
        (
            "it leaves the window during its rerun, and comes back",
            Some(&[PUBLISHING, FAILED]),
            &[&[FAILED], &[PASSED, FAILED], &[NEXT, PASSED, FAILED]],
            &["health c passed"],
        ),
        (
            "it is not in the window at first",
            None,
            &[&[FAILED], &[PASSED, FAILED]],
            &[],
        ),
        (
            "the failure is not in the window at first",
            None,
            &[&[PASSED], &[PASSED, FAILED]],
            &[],
        ),
        (
            "a newer commit ends the failure while it is out of the window",
            Some(&[PUBLISHING, FAILED]),
            &[&[FAILED], &[NEXT, FAILED], &[NEXT, PASSED, FAILED]],
            next_recovers,
        ),
        (
            "its rerun fails another check, and that one is then skipped",
            Some(&[PUBLISHING, FAILED]),
            &[
                &[SHIP_FAILED, FAILED],
                &[SHIP_SKIPPED, FAILED],
                &[NEXT_SKIPPED, SHIP_SKIPPED, FAILED],
            ],
            &[
                "release b failed",
                "health c passed",
                "release c passed, recovers",
            ],
        ),
        (
            "another check failed later, but without its prerequisites",
            Some(&[SHIP_SKIPPED, BLOCKED]),
            &[&[NEXT, SHIP_SKIPPED, BLOCKED]],
            &["health a failed", "health c passed, recovers"],
        ),
        (
            "it had passed in the stored commits",
            Some(&[PASSED, FAILED]),
            &[&[PASSED, FAILED], &[NEXT, PASSED, FAILED]],
            &["health c passed"],
        ),
    ];
    for (case, stored, polls, expected) in cases {
        let announced = announced_after_upgrade(&config, saved.clone(), *stored, polls);
        assert_eq!(announced, *expected, "{case}");
    }

    let mut saved = saved;
    saved["source"]["z"] = passed;
    saved["release"]["z"] = failed_on("z", &["ship@two"]);
    let polls: &[Rows] = &[&[RERUNNING, FAILED, UNKNOWN], &[PASSED, FAILED, UNKNOWN]];
    let stored: Rows = &[SKIPPED, FAILED, UNKNOWN];
    assert_eq!(
        announced_after_upgrade(&config, saved, Some(stored), polls),
        ["release b passed, recovers"],
        "another failure whose checks are still unknown"
    );
}

#[tokio::test]
async fn malformed_repo_watch_state_reseeds_without_historical_events() {
    let store = TempStore::open().unwrap();
    let repo = "org/repo";
    let now = 1_700_000_000;
    for malformed in [
        "{",
        r#"{"wrong":"shape"}"#,
        r#"{"pulls":{"wrong":"shape"},"gates":{}}"#,
    ] {
        store
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO repo_watch_state (repo, state_json, updated_at)
                     VALUES (?1, ?2, 0)",
                    [repo, malformed],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let pulls = serde_json::from_value(json!({
            "open": { "9": { "head_sha": "a".repeat(40) } },
            "merged": {},
            "closed": {}
        }))
        .unwrap();
        let observation = Observation {
            repo: repo.to_owned(),
            now,
            pulls,
            pull_numbers: [9].into(),
            main_commit_window: BTreeSet::new(),
            gates: IssueGates::new(),
            work: None,
            health: None,
            attention: None,
            disarmed_limit: None,
            sidecars: SidecarObservations::default(),
            open_pulls: OpenPulls::default(),
            default_qa: None,
            closing: ClosingEvidence::default(),
        };
        let events = store
            .reconcile_watch_state_with_events(repo, now, |previous| {
                observation.reconcile(previous)
            })
            .await
            .unwrap();
        assert!(events.is_empty(), "{malformed} emitted {events:?}");
    }

    let stored: String = store
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT state_json FROM repo_watch_state WHERE repo = ?1",
                [repo],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    let saved: RepoWatchState = serde_json::from_str(&stored).unwrap();
    assert!(saved.pulls.open.contains_key(&9));
    assert!(
        store
            .query_events_since(Some(repo), 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn failure_alerts(
    core: &DaemonCore,
    record: &RepoRecord,
    rows: &mut LoadedRepoState,
) -> [bool; 2] {
    rows.pulls[0].auto_merge = true;
    let attention = rows.plan(record, None, None, None).unwrap().pr_attention;
    let reconciled = core.reconcile(&record.repo, None).await.unwrap();
    [
        attention
            .iter()
            .any(|entry| matches!(entry.detail, PrAttentionDetail::ReviewBlocked { .. })),
        reconciled
            .actions
            .iter()
            .any(|entry| matches!(entry.action, ReconcileAction::WakeCheckFailed { .. })),
    ]
}

fn armed_goal_outcome(record: &RepoRecord, rows: &mut LoadedRepoState) -> GoalOutcome {
    const ISSUE: u64 = 42;
    rows.pulls[0].auto_merge = true;
    let control = make_issue(&record.repo, 1, "open");
    let target = IssueRecord {
        issue_type: Some("Task".into()),
        milestone: Some("v1".into()),
        labels: ["area: core", "priority: p1", "spec: draft"]
            .map(Into::into)
            .into(),
        body: "## Goal\nShip.\n\n## Done when\n- [ ] Passes.\n\n## Out of scope\nNone.\n\n\
               ## Choices made\nDirect.\n"
            .into(),
        ..make_issue(&record.repo, ISSUE, "open")
    };
    rows.issues = vec![control, target];
    rows.relation_completeness = RelationCompleteness::complete();
    let catalog = complete_repo_catalog(&record.default_branch, record.config_yaml.as_deref());
    rows.repo_catalog = Some(catalog);
    let goal = GoalInput {
        goal: Goal {
            version: 1,
            select: Expression::Issue(ISSUE),
        },
    };
    let plan = rows.plan(record, Some(&goal), None, None).unwrap().plan;
    let progress = plan.goal.unwrap();
    assert_eq!(progress.reasons, Vec::<String>::new());
    let [work] = progress.remaining.as_slice() else {
        panic!("{:?}", progress.remaining)
    };
    assert_eq!(
        work.state,
        DerivedState::InReview.as_str(),
        "{:?}",
        work.reasons
    );
    progress.outcome
}

async fn held_gate_review(core: &DaemonCore, repo: &str, head: &str) -> &'static str {
    let store = &core.store;
    let waiting = json!({
        "pulls": { "open": {}, "merged": {}, "closed": {} }, "gates": {},
        "sidecars": { "waiting_gates": { "7": {
            "head": head, "conclusion": "failure", "ts_unix": TEST_BASE_UNIX,
            "reasons": ["pair_review_in_progress", "qa_verdict_failed"],
        }}},
    });
    let waiting: RepoWatchState = serde_json::from_value(waiting).unwrap();
    core.commit_watch_state(repo, TEST_BASE_UNIX, |_| (Some(waiting), Vec::new()))
        .await
        .unwrap();
    let owed = Some(BTreeSet::new());
    assert!(hold_pulls(core, repo, Vec::new(), owed).await.unwrap());
    let events = store.query_events_since(Some(repo), 0, 100).await.unwrap();
    let released =
        events
            .iter()
            .find_map(|event| match serde_json::from_str(&event.payload_json) {
                Ok(WatchEvent::AcceptanceGateHeld { reasons, .. }) => Some(reasons.join(",")),
                _ => None,
            });
    match released.as_deref() {
        None => "pending",
        Some("qa_verdict_failed") => "passed",
        Some("pair_review_not_approved,qa_verdict_failed") => "failed",
        Some(other) => panic!("{repo}: {other}"),
    }
}

#[tokio::test]
async fn every_pair_review_reader_trusts_only_the_latest_run_of_the_reviewer_app() {
    const APP: u64 = REVIEWER_APP_ID;
    const NAME: &str = "Pair review";
    const PR: u64 = 7;
    const CONFIG: &str =
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  required_checks: [Pair review]\n";
    let run = |id: Option<u64>, app: Option<u64>, name: &str, state: &str| {
        let mut run = json!({ "name": name, "state": state, "issuer": "pair" });
        if let Some(id) = id {
            run["id"] = json!(id);
        }
        if let Some(app) = app {
            run["app_id"] = json!(app);
        }
        run
    };
    let ours = |id, state| run(id, Some(APP), NAME, state);
    let approval = ours(Some(1), "SUCCESS");
    let another_app = run(Some(1), Some(9), NAME, "SUCCESS");
    let without_app = run(Some(1), None, NAME, "SUCCESS");
    let zero_app = run(Some(1), Some(0), NAME, "SUCCESS");
    let other_case = run(Some(1), Some(APP), "pair review", "SUCCESS");
    let foreign_failure = run(Some(2), Some(9), NAME, "FAILURE");
    let foreign_pending = run(Some(2), Some(9), NAME, "PENDING");
    let cases = [
        ("approval", Some(APP), vec![approval.clone()], "passed"),
        ("no run", Some(APP), vec![], "pending"),
        ("another App", Some(APP), vec![another_app], "pending"),
        ("no App", Some(APP), vec![without_app], "pending"),
        ("unknown reviewer", None, vec![approval.clone()], "pending"),
        ("zero reviewer", Some(0), vec![zero_app], "pending"),
        ("other letter case", Some(APP), vec![other_case], "pending"),
        (
            "newer failure by another App",
            Some(APP),
            vec![approval.clone(), foreign_failure],
            "passed",
        ),
        (
            "newer pending run by another App",
            Some(APP),
            vec![ours(Some(1), "FAILURE"), foreign_pending],
            "failed",
        ),
        (
            "newer run failed",
            Some(APP),
            vec![ours(Some(2), "FAILURE"), approval.clone()],
            "failed",
        ),
        (
            "older failure without an App",
            Some(APP),
            vec![
                run(Some(1), None, NAME, "FAILURE"),
                ours(Some(2), "SUCCESS"),
            ],
            "passed",
        ),
        (
            "newer run is pending",
            Some(APP),
            vec![ours(Some(2), "PENDING"), approval.clone()],
            "pending",
        ),
        (
            "newer run has no App",
            Some(APP),
            vec![approval.clone(), run(Some(2), None, NAME, "FAILURE")],
            "pending",
        ),
        (
            "newer run passed",
            Some(APP),
            vec![ours(Some(2), "SUCCESS"), ours(Some(1), "FAILURE")],
            "passed",
        ),
        (
            "runs without IDs conflict",
            Some(APP),
            vec![ours(None, "FAILURE"), ours(None, "SUCCESS")],
            "failed",
        ),
        (
            "a run without an ID is pending",
            Some(APP),
            vec![ours(None, "PENDING"), ours(None, "SUCCESS")],
            "pending",
        ),
    ];

    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let mut config = test_daemon_config(tmp.path(), None);
    config.disable_auto_merge = true;
    let daemon = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(TEST_BASE_UNIX))
        .with_tracker_write(writer.clone())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let store = &core.store;
    let mut wrong = Vec::new();
    for (index, (case, reviewer, checks, expected)) in cases.into_iter().enumerate() {
        writer.state().reviewer_app_id = reviewer;
        let repo = format!("acme/app-{index}");
        let head = "a".repeat(40);
        let record = RepoRecord {
            config_yaml: Some(CONFIG.into()),
            ..make_repo(&repo)
        };
        store.upsert_repo(record.clone()).await.unwrap();
        let lane = LaneRecord {
            state: LaneState::Exited,
            pr_number: Some(PR),
            exit_cause: Some(FOUNDER_HAND_BACK.to_owned()),
            ..starting_lane(&format!("attempt-{index}"), &repo, 42, 1)
        };
        store.insert_lane(lane).await.unwrap();
        let pull = PullRecord {
            branch: "feat/42-example".into(),
            closing_issues: vec![42],
            draft: true,
            ..make_pull(&repo, PR, &head, &"b".repeat(40))
        };
        store.upsert_pull(pull).await.unwrap();

        let update = PrHydrationUpdate {
            head_sha: &head,
            checks: Some(CheckSnapshot {
                fence: core.check_fence(&repo, PR).await.unwrap(),
                checks: serde_json::from_value(Value::Array(checks)).unwrap(),
            }),
            reviews: None,
        };
        let tracker = daemon.sync_context().unwrap().tracker();
        let applied = tracker.apply_pr_checks_and_reviews(&record, PR, update);
        let VerificationResult::Applied { checks_passed, .. } = applied.await.unwrap() else {
            panic!("{case}: the checks were not applied");
        };

        let status = json!({ "repo": repo, "pr": PR });
        let status = rpc_ok(daemon.socket_path(), "pr.status", status).await;
        let gate = status["gates"][0]["state"].as_str().unwrap();

        let ready = PrReadyParams {
            repo: repo.clone(),
            pr: PR,
            dry_run: true,
        };
        let ready = handle_pr_ready(core, ready).await.unwrap().action == PrReadyAction::Ready;

        let mut pull = store.get_pull(&repo, PR).await.unwrap().unwrap();
        pull.draft = false;
        store.upsert_pull(pull).await.unwrap();
        let mut rows = core.load_repo_state(&record, false).await.unwrap();
        let settled = core.settle_pr_only(&record, &[], &rows, None).await;
        settled.unwrap();
        let alerts = failure_alerts(core, &record, &mut rows).await;
        let outcome = armed_goal_outcome(&record, &mut rows);
        let notices = store.list_notices(Some(&repo), true).await.unwrap();
        let handed_back = notices
            .iter()
            .any(|notice| notice.notice_id.starts_with("pr-only-handoff:"));

        let watched = held_gate_review(core, &repo, &head).await;

        let approved = expected == "passed";
        let failed = [expected == "failed"; 2];
        let observed = (checks_passed, gate, ready, handed_back, watched, alerts);
        let wanted = (approved, expected, approved, approved, expected, failed);
        let wanted_outcome = match expected {
            "failed" => GoalOutcome::Unresolved,
            _ => GoalOutcome::Waiting,
        };
        if outcome != wanted_outcome {
            wrong.push(format!(
                "{case}: goal {outcome:?}, expected {wanted_outcome:?}"
            ));
        }
        if observed != wanted {
            wrong.push(format!("{case}: {observed:?}, expected {wanted:?}"));
        }
    }
    daemon.shutdown().await.unwrap();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

struct DecliningMergePlan;

impl MergePlanEvaluator for DecliningMergePlan {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            Ok(MergePlanDecision {
                repo: request.repo,
                pr: request.pr,
                head_sha: request.head_sha,
                arm: false,
                reasons: Vec::new(),
            })
        })
    }
}

async fn planning_failures(daemon: &ForemandDaemon, repo: &str) -> Vec<String> {
    let mut failures = Vec::new();
    for select in [json!({ "type": "Feature" }), json!({ "priority": "p1" })] {
        for op in ["bootstrap", "plan", "reconcile", "refine.next"] {
            let params = json!({ "repo": repo, "goal": { "version": 1, "select": select } });
            match rpc_call(daemon.socket_path(), op, params).await.payload {
                RpcPayload::Ok { .. } => {}
                other => failures.push(format!("{op} {select}: {other:?}")),
            }
        }
    }
    failures
}

async fn rearm_lacks_catalog(daemon: &ForemandDaemon, repo: &str, pr: u64) -> bool {
    let params = json!({ "repo": repo, "pr": pr, "dry_run": true });
    let rearm = rpc_ok(daemon.socket_path(), "tracker.rearm", params).await;
    let reason = rearm["results"][0]["reason"].as_str().unwrap();
    reason.contains("repo-catalog-unavailable")
}

#[tokio::test]
async fn a_catalog_refresh_keeps_goal_planning_available_and_holds_arming() {
    const PR: u64 = 7;
    const CONFIG: &str =
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  required_checks: [Pair review]\n";
    let is_catalog_query = |call: &RecordedCall| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed"));
    let tmp = TempDir::new().unwrap();
    let writer = Arc::new(MockTrackerClient::new(1));
    let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(TEST_BASE_UNIX))
        .with_tracker_write(writer.clone())
        .with_merge_planner(Arc::new(DecliningMergePlan))
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let store = &core.store;
    let tracker = daemon.sync_context().unwrap().tracker();

    for outcome in ["usable", "failed", "incomplete"] {
        let repo = format!("acme/{outcome}");
        let head = "a".repeat(40);
        let record = RepoRecord {
            config_yaml: Some(CONFIG.into()),
            ..make_repo(&repo)
        };
        store.upsert_repo(record.clone()).await.unwrap();
        let usable = seed_repo_catalog(core, &repo, "main", Some(CONFIG));
        core.set_relation_completeness(&repo, RelationCompleteness::complete());
        let issue = IssueRecord {
            labels: vec!["area: core".into(), "priority: p1".into()],
            ..make_issue(&repo, 42, "open")
        };
        store.upsert_issue(issue).await.unwrap();
        let lane = LaneRecord {
            state: LaneState::Running,
            pr_number: Some(PR),
            ..starting_lane(&format!("attempt-{outcome}"), &repo, 42, 1)
        };
        store.insert_lane(lane).await.unwrap();
        let pull = PullRecord {
            closing_issues: vec![42],
            ..make_pull(&repo, PR, &head, &"b".repeat(40))
        };
        writer.seed_pull(&repo, PR, MockPull::open(&pull.branch, &head, vec![42]));
        writer.arm_pull(&repo, PR);
        store.upsert_pull(pull).await.unwrap();
        let approval = json!([
            { "id": 1, "name": "Pair review", "state": "SUCCESS", "app_id": REVIEWER_APP_ID },
        ]);
        let update = PrHydrationUpdate {
            head_sha: &head,
            checks: Some(CheckSnapshot {
                fence: core.check_fence(&repo, PR).await.unwrap(),
                checks: serde_json::from_value(approval).unwrap(),
            }),
            reviews: None,
        };
        let applied = tracker.apply_pr_checks_and_reviews(&record, PR, update);
        let VerificationResult::Applied { owed, .. } = applied.await.unwrap() else {
            panic!("{outcome}: the approval was not applied");
        };
        assert_eq!(owed.len(), 1, "{outcome}: {owed:?}");
        let arm_is_held = async || {
            tracker.settle_all(&repo, &owed).await;
            !store.owed_follow_ups(&repo).await.unwrap().is_empty()
        };

        let mut published = usable.clone();
        published.complete = outcome != "incomplete";
        writer.state().catalog = Some(published);
        if outcome == "failed" {
            writer.fail_when(is_catalog_query);
        }
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let gate = (entered.clone(), release.clone());
        writer.delay_answers(move |call| {
            let (entered, release) = gate.clone();
            is_catalog_query(call).then(|| {
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                }) as _
            })
        });
        let (refreshed, ()) = tokio::join!(core.refresh_repo_catalog(&record), async {
            entered.notified().await;
            let failures = planning_failures(&daemon, &repo).await;
            assert!(failures.is_empty(), "{outcome} in flight: {failures:#?}");
            assert!(
                rearm_lacks_catalog(&daemon, &repo, PR).await,
                "{outcome} in flight"
            );
            assert!(arm_is_held().await, "{outcome} in flight");
            release.notify_one();
        });
        assert_eq!(refreshed.is_err(), outcome == "failed", "{refreshed:?}");
        writer.clear_faults();

        if outcome != "usable" {
            let failures = planning_failures(&daemon, &repo).await;
            assert_eq!(failures.len(), 8, "{outcome} published: {failures:#?}");
            assert!(
                rearm_lacks_catalog(&daemon, &repo, PR).await,
                "{outcome} published"
            );
            assert!(arm_is_held().await, "{outcome} published");
            writer.state().catalog = Some(usable);
            core.refresh_repo_catalog(&record).await.unwrap();
        }
        let failures = planning_failures(&daemon, &repo).await;
        assert!(failures.is_empty(), "{outcome} recovered: {failures:#?}");
        assert!(
            !rearm_lacks_catalog(&daemon, &repo, PR).await,
            "{outcome} recovered"
        );
        assert!(!arm_is_held().await, "{outcome} recovered");
    }
    daemon.shutdown().await.unwrap();
}
