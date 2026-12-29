use foreman_contract::config::ForemanConfig;
use foreman_contract::health::{CheckIdentity, incident_fingerprint};
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_protocol::{HealthStatus, ReleaseLifecycleState};
use foreman_store::test_support::TempStore;
use serde_json::json;

use super::health::REMEMBERED_COMMITS;
use super::*;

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
