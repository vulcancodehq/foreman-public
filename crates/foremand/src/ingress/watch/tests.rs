use foreman_contract::snapshot::MainCommit;
use foreman_store::test_support::TempStore;
use serde_json::json;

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
fn persisted_watch_state_keeps_only_current_health_and_retained_pull_history() {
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
            "source": {
                "aged-out": { "status": "failed" },
                "in-window": { "status": "passed" }
            },
            "release": {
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
        )),
        attention: None,
        disarmed_limit: None,
        sidecars: SidecarObservations::default(),
        default_qa: None,
    };
    let (next, events) = observed.reconcile(Some(old));
    assert!(events.is_empty());
    let saved = serde_json::to_value(next).unwrap();
    for series in ["source", "release"] {
        let known = saved["health"][series].as_object().unwrap();
        assert_eq!(
            known.keys().map(String::as_str).collect::<Vec<_>>(),
            ["in-window"]
        );
    }
    let merged = saved["pulls"]["merged"].as_object().unwrap();
    assert_eq!(
        merged.keys().map(String::as_str).collect::<Vec<_>>(),
        ["4", "5"]
    );
    assert_eq!(saved["pulls"]["closed"], json!({}));
}

#[tokio::test]
async fn malformed_repo_watch_state_reseeds_without_historical_events() {
    let store = TempStore::open().unwrap();
    let repo = "org/repo";
    let now = 1_700_000_000;
    for malformed in [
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
            default_qa: None,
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
