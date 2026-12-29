use std::collections::HashSet;
use std::sync::Arc;

use foreman_protocol::{IssueRelationKind, LaneState, PressureLevel};
use foreman_runtime::StaticPressureProbe;
use foreman_store::tracker::PullEffects;
use foreman_store::{IssueRelation, LaneRecord, LaneTransition, PullRecord, format_rfc3339_utc};
use foreman_test_support::rpc_ok;
use foremand::test_support::{WhClient, test_daemon_config};
use foremand::{
    DaemonConfig, DeltaIssue, DeltaPull, ForemandBuilder, ForemandDaemon, InMemoryBrokerClient,
};
use serde_json::{Value, json};

use super::timed_alerts::{
    NOW, QuietGitHub, REPO, Rig, WEBHOOK_SECRET, lane, pull, ready_issue, register, seen, sha, sync,
};

const MERGED: i64 = NOW + 10;

fn config(rig: &Rig) -> DaemonConfig {
    test_daemon_config(rig.tmp.path(), Some(WEBHOOK_SECRET))
}

async fn start(rig: &Rig, config: DaemonConfig, github: &Arc<QuietGitHub>) -> ForemandDaemon {
    let normal = StaticPressureProbe::with_level(PressureLevel::Normal);
    ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(rig.clock.clone())
        .with_pressure_probe(Arc::new(normal))
        .with_delta_client(github.clone())
        .with_tracker_write(rig.tracker.clone())
        .start()
        .await
        .unwrap()
}

fn hooks(daemon: &ForemandDaemon) -> WhClient {
    WhClient::new(daemon.webhook_addr().unwrap(), Some(WEBHOOK_SECRET))
}

#[derive(Clone, Copy, Debug)]
enum Route {
    Webhook,
    Catchup,
}

struct Watched {
    rig: Rig,
    github: Arc<QuietGitHub>,
    daemon: ForemandDaemon,
    route: Route,
}

impl Watched {
    async fn start(route: Route) -> Self {
        let rig = Rig::new();
        let github = Arc::new(QuietGitHub {
            reachable: true,
            relations: vec![IssueRelation {
                parent_or_blocked: 7,
                child_or_blocker: 5,
                kind: IssueRelationKind::BlockedBy,
            }],
            ..QuietGitHub::default()
        });
        let daemon = start(&rig, config(&rig), &github).await;
        Watched {
            rig,
            github,
            daemon,
            route,
        }
    }

    async fn webhook(&self, event: &str, body: Value) {
        let delivery = uuid::Uuid::new_v4().to_string();
        hooks(&self.daemon).ok(event, &delivery, body).await;
    }

    async fn issue(&self, state: &str, updated_at: i64) {
        match self.route {
            Route::Webhook => {
                let issue = json!({
                    "number": 5, "state": state, "updated_at": format_rfc3339_utc(updated_at),
                });
                let body = json!({"repository": {"full_name": REPO}, "issue": issue});
                self.webhook("issues", body).await;
            }
            Route::Catchup => {
                let issue = ready_issue(5, &sha('a'), "");
                self.github.issues.lock().unwrap().push(DeltaIssue {
                    number: 5,
                    state: state.into(),
                    title: issue.title,
                    body: issue.body,
                    labels: issue.labels,
                    milestone: issue.milestone,
                    issue_type: issue.issue_type,
                    updated_at,
                });
                sync(&self.daemon).await;
            }
        }
    }

    /// Delivers `(number, closes, state, base)` rows, all in one sync for catch-up.
    async fn pulls(&self, rows: &[(u64, u64, &str, &str)], updated_at: i64) {
        for &(number, closes, state, base) in rows {
            match self.route {
                Route::Webhook => {
                    let body = pull_event(number, closes, state, base, updated_at);
                    self.webhook("pull_request", body).await;
                }
                Route::Catchup => self.github.pulls.lock().unwrap().push(DeltaPull {
                    number,
                    head_sha: sha('c'),
                    base_sha: sha('a'),
                    base_ref: base.into(),
                    branch: format!("feat/{closes}"),
                    state: state.into(),
                    draft: false,
                    auto_merge: false,
                    body: None,
                    closing_issues: vec![closes],
                    merge_sha: None,
                    updated_at,
                }),
            }
        }
        if matches!(self.route, Route::Catchup) {
            sync(&self.daemon).await;
        }
    }

    async fn became_ready(&self) -> Vec<u64> {
        let seen = seen(&self.daemon).await.into_iter();
        seen.filter(|event| event.2 == "became_ready")
            .map(|event| event.1)
            .collect()
    }
}

fn pull_event(number: u64, closes: u64, state: &str, base: &str, updated_at: i64) -> Value {
    let merged = state == "merged";
    json!({
        "action": if state == "open" { "opened" } else { "closed" },
        "repository": {"full_name": REPO},
        "pull_request": {
            "number": number,
            "state": if merged { "closed" } else { state },
            "merged": merged,
            "merge_commit_sha": merged.then(|| sha('d')),
            "draft": false,
            "body": format!("Closes #{closes}"),
            "updated_at": format_rfc3339_utc(updated_at),
            "head": {"sha": sha('c'), "ref": format!("feat/{closes}")},
            "base": {"sha": sha('a'), "ref": base},
        }
    })
}

#[tokio::test]
async fn a_merged_issue_becomes_ready_only_if_it_is_open_after_the_merge() {
    let cases = [
        ("closed later", "main", NOW, false, "closed"),
        ("closed after a restart", "main", NOW, true, "closed"),
        (
            "edited in the merge's second",
            "main",
            MERGED,
            false,
            "closed",
        ),
        ("reopened", "main", NOW, false, "open"),
        ("reopened after a restart", "main", NOW, true, "open"),
        ("merged elsewhere", "release/1", NOW, false, "open"),
    ];
    for (route, (case, base, last_open, restart, state)) in [Route::Webhook, Route::Catchup]
        .into_iter()
        .flat_map(|route| cases.map(|case| (route, case)))
    {
        let case = format!("{route:?}: {case}");
        let mut watched = Watched::start(route).await;
        register(&watched.daemon).await;
        let mut issue = ready_issue(5, &sha('a'), "");
        issue.updated_at = last_open;
        let blocked = ready_issue(7, &sha('a'), "");
        let store = &watched.daemon.core().store;
        store.upsert_issues(vec![issue, blocked]).await.unwrap();
        sync(&watched.daemon).await;
        let both = |state| [(10, 5, state, base), (11, 105, state, base)];
        watched.pulls(&both("open"), NOW).await;
        sync(&watched.daemon).await;
        assert_eq!(watched.became_ready().await, [0; 0], "{case}");

        let after_merge: &[u64] = if base == "main" { &[] } else { &[5] };
        watched.pulls(&both("merged"), MERGED).await;
        assert_eq!(watched.became_ready().await, after_merge, "{case}");
        if restart {
            watched.daemon.shutdown().await.unwrap();
            watched.daemon = start(&watched.rig, config(&watched.rig), &watched.github).await;
        }
        sync(&watched.daemon).await;
        assert_eq!(watched.became_ready().await, after_merge, "{case}");

        let after_issue = if state == "closed" { [7] } else { [5] };
        watched.issue(state, MERGED + 1).await;
        assert_eq!(watched.became_ready().await, after_issue, "{case}");
        sync(&watched.daemon).await;
        assert_eq!(watched.became_ready().await, after_issue, "{case}");
        watched.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_merge_holds_its_issue_however_it_was_first_observed() {
    let cases = [
        (None, "main", true),
        (None, "release/1", false),
        (Some(("closed", "main")), "main", true),
        (Some(("open", "main")), "", true),
        (Some(("open", "main")), "release/1", false),
        (Some(("open", "release/1")), "main", true),
        (Some(("open", "release/1")), "", false),
    ];
    for (route, (known, base, held)) in [Route::Webhook, Route::Catchup]
        .into_iter()
        .flat_map(|route| cases.map(|case| (route, case)))
    {
        let case = format!("{route:?}: {known:?}, then merged into {base:?}");
        let watched = Watched::start(route).await;
        register(&watched.daemon).await;
        let store = &watched.daemon.core().store;
        let issue = ready_issue(5, &sha('a'), "");
        store.upsert_issue(issue).await.unwrap();
        let claims = |state| (12, 5, state, "main");
        let mut before = vec![claims("open")];
        before.extend(known.map(|(state, base)| (10, 5, state, base)));
        watched.pulls(&before, NOW).await;
        sync(&watched.daemon).await;
        assert_eq!(watched.became_ready().await, [0; 0], "{case}");

        let pruning = (11, 105, "merged", "main");
        let merge = [(10, 5, "merged", base), pruning, claims("closed")];
        watched.pulls(&merge, MERGED).await;
        sync(&watched.daemon).await;
        let after_merge: &[u64] = if held { &[] } else { &[5] };
        assert_eq!(watched.became_ready().await, after_merge, "{case}");

        watched.issue("open", MERGED + 1).await;
        assert_eq!(watched.became_ready().await, [5], "{case}");
        watched
            .pulls(&[(10, 5, "merged", "main")], MERGED + 5)
            .await;
        watched.issue("open", MERGED + 6).await;
        assert_eq!(watched.became_ready().await, [5], "{case}");
        watched.daemon.shutdown().await.unwrap();
    }
}

fn bound_lane() -> LaneRecord {
    LaneRecord {
        pr_number: Some(10),
        ..lane(10, LaneState::Exited, Some(NOW))
    }
}

fn merged_pull(closes: u64) -> PullRecord {
    PullRecord {
        state: "merged".into(),
        closing_issues: vec![closes],
        updated_at: MERGED,
        ..pull(10)
    }
}

#[tokio::test]
async fn a_merge_settles_its_lane_even_if_the_default_branch_cannot_be_updated() {
    let rig = Rig::new();
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    let lane = bound_lane();
    store.insert_lane(lane.clone()).await.unwrap();
    store
        .record_main_health_head_commit(REPO, &sha('a'))
        .await
        .unwrap();
    let client = hooks(&daemon);
    let opened = pull_event(10, 110, "open", "main", NOW);
    client.ok("pull_request", "open", opened).await;
    let checks = |json: &'static str| {
        store.write_tx(move |tx| {
            tx.execute("UPDATE main_health_commits SET checks_json = ?1", [json])?;
            Ok(())
        })
    };
    checks("{").await.unwrap();

    let merge = pull_event(10, 110, "merged", "main", MERGED).to_string();
    let deliver = || client.raw(Some("pull_request"), Some("merge"), None, merge.as_bytes());
    assert_ne!(deliver().await.0, 200);
    let settled = store.get_lane(&lane.attempt_id).await.unwrap().unwrap();
    assert_eq!(settled.state, LaneState::Merged);
    let head = || async { store.get_repo(REPO).await.unwrap().unwrap().default_sha };
    assert_eq!(head().await, Some(sha('a')));

    checks("[]").await.unwrap();
    let (status, reply) = deliver().await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["detail"]["verified_lanes"], 0);
    assert_eq!(head().await, Some(sha('d')));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_crash_between_a_merge_and_its_settlement_keeps_the_live_lane_until_teardown() {
    for exits_while_down in [false, true] {
        let rig = Rig::new();
        let github = Arc::new(QuietGitHub {
            reachable: true,
            ..QuietGitHub::default()
        });
        let mut config = config(&rig);
        config.stop_running_lanes_on_shutdown = false;
        let daemon = start(&rig, config.clone(), &github).await;
        register(&daemon).await;
        let store = &daemon.core().store;
        let issue = ready_issue(5, &sha('a'), "");
        store.upsert_issue(issue).await.unwrap();
        let launch = json!({"repo": REPO, "issues": [5]});
        let launched = rpc_ok(daemon.socket_path(), "launch", launch).await;
        let id = launched["launched"][0]["attempt_id"].as_str().unwrap();
        let client = hooks(&daemon);
        let opened = pull_event(10, 5, "open", "main", NOW);
        client.ok("pull_request", "open", opened).await;
        let running = store.get_lane(id).await.unwrap().unwrap();
        assert_eq!(running.state, LaneState::Running);
        sync(&daemon).await;
        let leases = store.list_port_leases().await.unwrap();
        assert_eq!(leases.len(), 1);

        let effects = PullEffects {
            base_ref: Some("main".into()),
            ..PullEffects::default()
        };
        store
            .upsert_pull_with_effects(merged_pull(5), effects, MERGED)
            .await
            .unwrap();
        daemon.shutdown().await.unwrap();
        if exits_while_down {
            let group = nix::unistd::Pid::from_raw(running.pid.unwrap().try_into().unwrap());
            nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL).unwrap();
            let _ = nix::sys::wait::waitpid(group, None);
        }

        let daemon = start(&rig, config, &github).await;
        let store = &daemon.core().store;
        let recovered = store.get_lane(id).await.unwrap().unwrap();
        if exits_while_down {
            assert_eq!(recovered.state, LaneState::Merged);
        } else {
            assert_eq!(
                (recovered.state, recovered.pid),
                (LaneState::Running, running.pid)
            );
            assert_eq!(store.list_port_leases().await.unwrap(), leases);
        }

        let client = hooks(&daemon);
        let merge = || pull_event(10, 5, "merged", "main", MERGED);
        let lifecycle = daemon.try_lifecycle().unwrap();
        let (_, _, verified) = tokio::join!(
            client.ok("pull_request", "merge", merge()),
            client.ok("pull_request", "merge-again", merge()),
            lifecycle.verify_repo(REPO, false),
        );
        verified.unwrap();
        let settled = store.get_lane(id).await.unwrap().unwrap();
        assert_eq!((settled.state, settled.pid), (LaneState::Merged, None));
        assert!(store.list_port_leases().await.unwrap().is_empty());
        let again = lifecycle.verify_repo(REPO, false).await.unwrap();
        assert!(again.verified.is_empty());
        let rows = store.query_events_since(Some(REPO), 0, 100).await.unwrap();
        let merges = rows.iter().filter(|row| row.event_type == "pr_merged");
        assert_eq!(merges.count(), 1);
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn reconcile_reads_lanes_pulls_and_notices_at_one_revision() {
    let rig = Rig::new();
    let daemon = rig.start(true).await;
    register(&daemon).await;
    let store = &daemon.core().store;
    let lane = bound_lane();
    store.insert_lane(lane.clone()).await.unwrap();
    store.upsert_pull(merged_pull(110)).await.unwrap();
    let notice =
        json!({"repo": REPO, "kind": "warning", "message": "Exited", "issue": 110, "pr": 10});
    rpc_ok(daemon.socket_path(), "notify", notice).await;

    let settle = || async {
        let merged = LaneTransition::Merged {
            pr_number: Some(10),
            ended_at: MERGED,
        };
        store
            .transition_lane(&lane.attempt_id, merged)
            .await
            .unwrap();
        HashSet::new()
    };
    let during = daemon.core().reconcile_with_tracker(REPO, None, settle);
    let during = serde_json::to_value(during.await.unwrap()).unwrap();
    let actions = |result: &Value| {
        let actions = result["actions"].as_array().unwrap().iter();
        actions
            .map(|action| action["action"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(actions(&during), ["verify_merged_pr", "review_notice"]);
    let after = daemon.core().reconcile(REPO, None).await.unwrap();
    assert_eq!(actions(&serde_json::to_value(after).unwrap()), [""; 0]);
    daemon.shutdown().await.unwrap();
}
