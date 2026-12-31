use foreman_protocol::{LaneAccount, LaneState, NoticeKind, WatchEvent};
use foreman_store::lanes::{FieldUpdate, LaneBindingUpdate, LaneCapability, RecentLaunchFailures};
use foreman_store::test_support::{TempStore, make_issue, make_pull, make_repo, starting_lane};
use foreman_store::{
    ApprovalRecord, DEFAULT_EVENT_RETENTION_SECS, ExitCommit, LaneRetirement, LaneThreadIdUpdate,
    LaneTransition, NewEvent, NoticeRecord, PullRecord, RouteExhaustionRecord, StoreConfig,
    StoreError,
};

#[tokio::test]
async fn recent_launch_failures_include_only_pre_spawn_failures_in_scope() {
    let store = TempStore::open().unwrap();
    let repo = "org/app";
    let other = "org/other";
    let now = 1_755_000_000;
    let since = now - 86_400;
    for repo in [repo, other] {
        store.upsert_repo(make_repo(repo)).await.unwrap();
    }
    for (issue, repo, ended_at, cause) in [
        (1, repo, since - 1, "spawn_failed: stale"),
        (2, repo, since, "mint_failed: unavailable"),
        (3, repo, now - 30, "workspace_provision_failed: denied"),
        (4, other, now - 10, "spawn_failed: refused"),
        (5, repo, now + 1, "spawn_failed: future"),
        (6, repo, now, "stopped"),
        (7, repo, now, "killed"),
        (8, repo, now, "retired"),
        (9, repo, now, "daemon_shutdown"),
        (10, repo, now, "daemon_restart_before_spawn"),
    ] {
        let attempt = format!("attempt-{issue}");
        store
            .insert_lane(starting_lane(&attempt, repo, issue, 1))
            .await
            .unwrap();
        store
            .transition_lane(
                &attempt,
                LaneTransition::RetiredWithoutProcess {
                    ended_at,
                    exit_cause: cause.to_owned(),
                },
            )
            .await
            .unwrap();
    }
    store
        .insert_lane(starting_lane("closed", repo, 11, 1))
        .await
        .unwrap();
    store
        .transition_lane("closed", LaneTransition::Retired { ended_at: now })
        .await
        .unwrap();

    for (repo, count, issue, at, cause) in [
        (None, 3, "org/other#4", now - 10, "spawn_failed: refused"),
        (
            Some(repo),
            2,
            "org/app#3",
            now - 30,
            "workspace_provision_failed: denied",
        ),
    ] {
        assert_eq!(
            store
                .recent_launch_failures(repo, since, now)
                .await
                .unwrap(),
            RecentLaunchFailures {
                count,
                latest_issue: Some(issue.to_owned()),
                latest_at: Some(at),
                latest_cause: Some(cause.to_owned()),
            }
        );
    }
    assert_eq!(
        store.recent_launch_failures(None, now, now).await.unwrap(),
        RecentLaunchFailures::default()
    );
}

#[tokio::test]
async fn recent_lane_durations_exclude_short_attempts_before_applying_the_limit() {
    let store = TempStore::open().unwrap();
    let repo = "org/app";
    let now = 1_755_000_000;
    store.upsert_repo(make_repo(repo)).await.unwrap();
    for (issue, state, age, duration) in [
        (1, LaneState::Exited, 15, 15),
        (2, LaneState::Exited, 59, 59),
        (3, LaneState::Exited, 60, 60),
        (4, LaneState::Merged, 180, 120),
    ] {
        let mut lane = starting_lane(&format!("attempt-{issue}"), repo, issue, 1);
        lane.state = state;
        lane.started_at = now - age;
        lane.ended_at = Some(lane.started_at + duration);
        store.insert_lane(lane).await.unwrap();
    }

    assert_eq!(
        store
            .recent_lane_durations(repo, now - 180, now, 2)
            .await
            .unwrap(),
        [60, 120]
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_pulls_acknowledge_linked_notices_without_clearing_open_issue_founder_notices() {
    let store = TempStore::open().unwrap();
    let repo = "org/app";
    store.upsert_repo(make_repo(repo)).await.unwrap();
    for (pr, state, issue) in [
        (1, "merged", None),
        (2, "closed", None),
        (3, "closed", Some(30)),
        (4, "merged", Some(40)),
    ] {
        let mut pull = make_pull(repo, pr, &"a".repeat(40), &"b".repeat(40));
        pull.closing_issues = issue.into_iter().collect();
        store.upsert_pull(pull.clone()).await.unwrap();
        if let Some(issue) = issue {
            store
                .upsert_issue(make_issue(repo, issue, "open"))
                .await
                .unwrap();
        }
        let pr_notice = format!("founder-notice:pull-{pr}");
        let issue_notice = format!("founder-notice:issue-{pr}");
        let launch_notice = format!("notice-launch-{pr}");
        let mut cases = vec![(&pr_notice, None, Some(pr), true)];
        if issue.is_some() {
            cases.extend([
                (&issue_notice, issue, None, state == "merged"),
                (&launch_notice, issue, None, true),
            ]);
        }
        for &(id, issue, pr, _) in &cases {
            store
                .upsert_notice(NoticeRecord {
                    notice_id: id.clone(),
                    repo: repo.to_owned(),
                    kind: NoticeKind::ActionRequired,
                    message: "Review required".to_owned(),
                    issue,
                    pr,
                    acknowledged: false,
                    created_at: pull.updated_at,
                    updated_at: pull.updated_at,
                })
                .await
                .unwrap();
        }
        pull.state = state.to_owned();
        pull.updated_at += 1;
        store.upsert_pull(pull).await.unwrap();
        for (id, _, _, acknowledged) in cases {
            assert_eq!(
                store.get_notice(id).await.unwrap().unwrap().acknowledged,
                acknowledged,
                "{state} pull #{pr}, {id}"
            );
        }
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn resync_acknowledges_late_notices_for_closed_issues_and_merged_pulls() {
    let store = TempStore::open().unwrap();
    let repo = "org/app";
    let other_repo = "org/other";
    for repo in [repo, other_repo] {
        store.upsert_repo(make_repo(repo)).await.unwrap();
    }
    let mut issues = vec![make_issue(repo, 1, "Closed"), make_issue(repo, 2, "open")];
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let pulls = [
        PullRecord {
            state: "Merged".to_owned(),
            closing_issues: vec![2],
            ..make_pull(repo, 3, &head, &base)
        },
        make_pull(repo, 4, &head, &base),
        PullRecord {
            state: "closed".to_owned(),
            ..make_pull(repo, 5, &head, &base)
        },
    ];
    store.upsert_issues(issues.clone()).await.unwrap();
    for pull in &pulls {
        store.upsert_pull(pull.clone()).await.unwrap();
    }

    let notice_at = 1_700_000_100;
    for (id, repo, issue, pr) in [
        ("closed-issue", repo, Some(1), None),
        ("open-issue", repo, Some(2), None),
        ("merged-pull", repo, None, Some(3)),
        ("open-pull", repo, None, Some(4)),
        ("closed-pull", repo, None, Some(5)),
        ("repo-wide", repo, None, None),
        ("other-repo", other_repo, Some(1), Some(3)),
    ] {
        store
            .upsert_notice(NoticeRecord {
                notice_id: id.to_owned(),
                repo: repo.to_owned(),
                kind: NoticeKind::ActionRequired,
                message: "Review required".to_owned(),
                issue,
                pr,
                acknowledged: false,
                created_at: notice_at,
                updated_at: notice_at,
            })
            .await
            .unwrap();
    }

    store.upsert_issues(issues.clone()).await.unwrap();
    for pull in &pulls {
        store.upsert_pull(pull.clone()).await.unwrap();
    }
    let open_ids: Vec<_> = store
        .list_notices(Some(repo), false)
        .await
        .unwrap()
        .into_iter()
        .map(|notice| notice.notice_id)
        .collect();
    assert_eq!(
        open_ids,
        ["closed-pull", "open-issue", "open-pull", "repo-wide"]
    );
    assert!(
        !store
            .get_notice("other-repo")
            .await
            .unwrap()
            .unwrap()
            .acknowledged
    );

    let notices = store.list_notices(None, true).await.unwrap();
    for issue in &mut issues {
        issue.updated_at = notice_at + 1;
    }
    store.upsert_issues(issues).await.unwrap();
    for mut pull in pulls {
        pull.updated_at = notice_at + 1;
        store.upsert_pull(pull).await.unwrap();
    }
    assert_eq!(store.list_notices(None, true).await.unwrap(), notices);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn lane_lifecycle_transitions_enforce_state_machine_and_clear_pid_on_parked_armed() {
    let store = TempStore::open().unwrap();
    store.upsert_repo(make_repo("org/app")).await.unwrap();

    let mut bad_lane = starting_lane("bad-parked", "org/app", 1, 1);
    bad_lane.state = LaneState::ParkedArmed;
    bad_lane.pid = Some(999);
    assert!(matches!(
        store.insert_lane(bad_lane).await,
        Err(StoreError::InvalidValue {
            field: "lanes.pid",
            ..
        })
    ));

    store
        .insert_lane(starting_lane("att-1", "org/app", 42, 1))
        .await
        .unwrap();
    assert_eq!(
        store
            .list_active_lanes(Some("org/app"))
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(matches!(
        store
            .transition_lane("att-1", LaneTransition::ParkedArmed { pr_number: Some(7) })
            .await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Starting,
            to: LaneState::ParkedArmed,
            ..
        })
    ));

    let running = store
        .transition_lane(
            "att-1",
            LaneTransition::Running {
                pid: Some(12345),
                start_time_ns: Some(9_876_543_210),
                thread_id: Some("thread-1".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(running.state, LaneState::Running);
    assert_eq!(running.pid, Some(12345));
    assert_eq!(running.start_time_ns, Some(9_876_543_210));

    let parked = store
        .transition_lane(
            "att-1",
            LaneTransition::ParkedArmed {
                pr_number: Some(101),
            },
        )
        .await
        .unwrap();
    assert_eq!(parked.state, LaneState::ParkedArmed);
    assert_eq!(parked.pid, None);
    assert_eq!(parked.start_time_ns, None);
    assert_eq!(parked.pr_number, Some(101));
    assert_eq!(store.list_active_lanes(None).await.unwrap().len(), 1);

    assert!(matches!(
        store
            .transition_lane(
                "att-1",
                LaneTransition::Running {
                    pid: Some(22222),
                    start_time_ns: Some(100),
                    thread_id: None,
                }
            )
            .await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::ParkedArmed,
            to: LaneState::Running,
            ..
        })
    ));

    let resuming = store
        .transition_lane(
            "att-1",
            LaneTransition::Resuming {
                pid: Some(23456),
                start_time_ns: Some(10_000_000_000),
                thread_id: Some("thread-2".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(resuming.state, LaneState::Resuming);
    assert_eq!(resuming.pid, Some(23456));

    let running_again = store
        .transition_lane(
            "att-1",
            LaneTransition::Running {
                pid: None,
                start_time_ns: None,
                thread_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(running_again.state, LaneState::Running);
    assert_eq!(running_again.pid, Some(23456));

    let reparked = store
        .transition_lane("att-1", LaneTransition::ParkedArmed { pr_number: None })
        .await
        .unwrap();
    assert_eq!(reparked.state, LaneState::ParkedArmed);
    assert_eq!(reparked.pid, None);
    assert_eq!(reparked.pr_number, Some(101));

    store
        .transition_lane(
            "att-1",
            LaneTransition::Resuming {
                pid: Some(33333),
                start_time_ns: Some(20_000_000_000),
                thread_id: None,
            },
        )
        .await
        .unwrap();

    let exited = store
        .transition_lane(
            "att-1",
            LaneTransition::Exited {
                exit_cause: Some("clean_exit".to_owned()),
                ended_at: 1_700_000_500,
                pr_number: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(exited.state, LaneState::Exited);
    assert_eq!(exited.pid, None);
    assert_eq!(exited.exit_cause.as_deref(), Some("clean_exit"));
    assert_eq!(exited.ended_at, Some(1_700_000_500));
    assert!(
        store
            .list_active_lanes(Some("org/app"))
            .await
            .unwrap()
            .is_empty()
    );

    let resume = LaneTransition::Resuming {
        pid: None,
        start_time_ns: None,
        thread_id: None,
    };
    let resuming = store.transition_lane("att-1", resume).await.unwrap();
    assert_eq!(resuming.exit_cause.as_deref(), Some("clean_exit"));
    store.mark_lane_spawn_attempted("att-1").await.unwrap();
    let attempted = store.get_lane("att-1").await.unwrap().unwrap();
    assert_eq!(attempted.exit_cause, None);
    store
        .transition_lane(
            "att-1",
            LaneTransition::Exited {
                exit_cause: Some("clean_exit".to_owned()),
                ended_at: 1_700_000_500,
                pr_number: None,
            },
        )
        .await
        .unwrap();

    let merged = store
        .transition_lane(
            "att-1",
            LaneTransition::Merged {
                pr_number: None,
                ended_at: 1_700_000_600,
            },
        )
        .await
        .unwrap();
    assert_eq!(merged.state, LaneState::Merged);
    assert_eq!(merged.pr_number, Some(101));

    assert!(matches!(
        store
            .transition_lane(
                "att-1",
                LaneTransition::Exited {
                    exit_cause: None,
                    ended_at: 1_700_000_700,
                    pr_number: None,
                }
            )
            .await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Merged,
            to: LaneState::Exited,
            ..
        })
    ));

    let retired = store
        .transition_lane(
            "att-1",
            LaneTransition::Retired {
                ended_at: 1_700_000_800,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (retired.state, retired.retirement),
        (LaneState::Retired, Some(LaneRetirement::Closed))
    );

    assert!(matches!(
        store
            .transition_lane(
                "att-1",
                LaneTransition::Resuming {
                    pid: None,
                    start_time_ns: None,
                    thread_id: None,
                }
            )
            .await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Retired,
            to: LaneState::Resuming,
            ..
        })
    ));

    assert!(matches!(
        store
            .transition_lane("missing", LaneTransition::Retired { ended_at: 100 })
            .await,
        Err(StoreError::NotFound { entity: "lane", .. })
    ));

    store
        .insert_lane(starting_lane("att-2", "org/app", 42, 2))
        .await
        .unwrap();
    let history = store.list_lanes_for_issue("org/app", 42).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|l| (l.attempt_id.as_str(), l.attempt_num))
            .collect::<Vec<_>>(),
        vec![("att-1", 1), ("att-2", 2)]
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn event_ring_buffer_prunes_by_age_and_max_rows_and_dedups_webhooks() {
    let store = TempStore::open_with_config(StoreConfig {
        event_retention_secs: DEFAULT_EVENT_RETENTION_SECS,
        event_max_rows: 5,
        ..StoreConfig::default()
    })
    .unwrap();

    let now = 2_000_000_000i64;
    let seven_days = DEFAULT_EVENT_RETENTION_SECS;

    let mut age_seqs = Vec::new();
    for (issue, created_at, expired) in [
        (1, now - seven_days - 10, 1),
        (2, now - seven_days - 1, 1),
        (3, now - seven_days, 0),
    ] {
        let (seq, stats) = store
            .append_event_and_prune(
                NewEvent {
                    repo: "org/app".to_owned(),
                    event_type: "pr_opened".to_owned(),
                    issue: Some(issue),
                    pr: Some(issue + 9),
                    payload_json: "{}".to_owned(),
                    created_at,
                },
                now,
            )
            .await
            .unwrap();
        age_seqs.push(seq);
        assert_eq!(stats.deleted_by_age, expired);
        assert_eq!(stats.deleted_by_cap, 0);
    }
    assert!(age_seqs.windows(2).all(|pair| pair[0] < pair[1]));

    let remaining = store.query_events_since(None, 0, 100).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].seq, age_seqs[2]);

    let mut last_seqs = Vec::new();
    for i in 0..7u64 {
        let watch = WatchEvent::PrOpened {
            repo: if i % 2 == 0 {
                "org/app".to_owned()
            } else {
                "org/other".to_owned()
            },
            issue: Some(100 + i),
            pr_number: 200 + i,
            issues: vec![100 + i],
            branch: None,
            armed: false,
            head_sha: format!("sha-{i}"),
            ts_unix: now - 100 + i as i64,
        };
        let ev = NewEvent::from_watch_event(&watch).unwrap();
        let (seq, stats) = store.append_event_and_prune(ev, now).await.unwrap();
        last_seqs.push(seq);
        assert_eq!(stats.deleted_by_age, 0);
        assert_eq!(stats.deleted_by_cap, u64::from(i >= 4));
    }

    let after_cap = store.query_events_since(None, 0, 100).await.unwrap();
    assert_eq!(
        after_cap.iter().map(|e| e.seq).collect::<Vec<_>>(),
        last_seqs[2..].to_vec()
    );

    let app_events = store
        .query_events_since(Some("org/app"), last_seqs[2], 10)
        .await
        .unwrap();
    assert!(app_events.iter().all(|e| e.repo == "org/app"));
    let timed_events = store
        .query_events_since_time(Some("Org/App"), now - 96, 10)
        .await
        .unwrap();
    assert_eq!(
        timed_events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        [last_seqs[6], last_seqs[4]]
    );
    assert!(app_events.iter().all(|e| e.seq > last_seqs[2]));

    let (new_seq, atomic_stats) = store
        .append_event_and_prune(
            NewEvent {
                repo: "org/app".to_owned(),
                event_type: "health_changed".to_owned(),
                issue: None,
                pr: None,
                payload_json: "{}".to_owned(),
                created_at: now,
            },
            now,
        )
        .await
        .unwrap();
    assert_eq!(atomic_stats.deleted_by_cap, 1);
    let final_events = store.query_events_since(None, 0, 100).await.unwrap();
    assert_eq!(final_events.len(), 5);
    assert_eq!(final_events.last().unwrap().seq, new_seq);

    assert!(
        store
            .record_webhook_delivery("deliv-1", Some("org/app"), "pull_request", now - 1000)
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_webhook_delivery("deliv-1", Some("org/app"), "pull_request", now - 500)
            .await
            .unwrap()
    );
    assert!(
        store
            .record_webhook_delivery("deliv-2", Some("org/app"), "check_run", now - 10)
            .await
            .unwrap()
    );
    assert_eq!(store.prune_webhook_deliveries(now - 500).await.unwrap(), 1);
    assert!(
        store
            .record_webhook_delivery("deliv-1", Some("org/app"), "pull_request", now)
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_webhook_delivery("deliv-2", Some("org/app"), "check_run", now)
            .await
            .unwrap()
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn governance_tables_crud_roundtrip() {
    let store = TempStore::open().unwrap();
    let now = 1_700_000_500i64;

    let notice = NoticeRecord {
        notice_id: "n-1".to_owned(),
        repo: "org/app".to_owned(),
        kind: NoticeKind::ActionRequired,
        message: "PR #5 has conflicts".to_owned(),
        issue: Some(12),
        pr: Some(5),
        acknowledged: false,
        created_at: 1_700_000_100,
        updated_at: 1_700_000_100,
    };
    store.upsert_notice(notice.clone()).await.unwrap();
    assert_eq!(store.get_notice("n-1").await.unwrap(), Some(notice));
    assert_eq!(
        store
            .list_notices(Some("org/app"), false)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(store.acknowledge_notice("n-1", now).await.unwrap());
    assert!(!store.acknowledge_notice("n-1", now + 1).await.unwrap());
    assert!(
        store
            .list_notices(Some("org/app"), false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .list_notices(Some("org/app"), true)
            .await
            .unwrap()
            .len(),
        1
    );

    store
        .upsert_route_exhaustion(RouteExhaustionRecord {
            role: "implementer".to_owned(),
            harness: "claude".to_owned(),
            route: "opus".to_owned(),
            reason: "quota".to_owned(),
            reset_at: Some(now - 10),
            marked_at: now - 100,
        })
        .await
        .unwrap();
    store
        .upsert_route_exhaustion(RouteExhaustionRecord {
            role: "reviewer".to_owned(),
            harness: "codex".to_owned(),
            route: "gpt5".to_owned(),
            reason: "rate_limit".to_owned(),
            reset_at: Some(now + 600),
            marked_at: now,
        })
        .await
        .unwrap();
    let active_routes = store.list_active_route_exhaustions(now).await.unwrap();
    assert_eq!(active_routes.len(), 1);
    assert_eq!(active_routes[0].route, "gpt5");
    assert_eq!(store.prune_expired_route_exhaustions(now).await.unwrap(), 1);
    assert_eq!(
        store
            .clear_route_exhaustions_matching("gpt5", Some("reviewer"), now, false)
            .await
            .unwrap(),
        1
    );
    assert!(
        store
            .list_active_route_exhaustions(now)
            .await
            .unwrap()
            .is_empty()
    );

    let approval = ApprovalRecord {
        approval_id: "ap-1".to_owned(),
        repo: "org/app".to_owned(),
        issue: Some(12),
        pr: Some(5),
        kind: "pair_review".to_owned(),
        decision: "approved".to_owned(),
        decided_by: "reviewer-daemon".to_owned(),
        commit_sha: Some("deadbeef".to_owned()),
        created_at: now,
    };
    store.insert_approval(approval).await.unwrap();
    assert_eq!(
        store
            .list_approvals("org/app", Some(12), Some(5))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .list_approvals("org/app", Some(99), None)
            .await
            .unwrap()
            .is_empty()
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_exit_and_its_exhaustion_mark_commit_together() {
    let store = TempStore::open().unwrap();
    let now = 1_755_000_000;
    let repo = "org/app";
    let commit_exit = async |issue: u64, route: &'static str, reset_at: Option<i64>| {
        let id = format!("exit-{issue}");
        store
            .commit_lane_exit(&id, now, move |_, _| {
                Ok(ExitCommit {
                    transition: LaneTransition::Exited {
                        exit_cause: Some("exited(1)".to_owned()),
                        ended_at: now,
                        pr_number: None,
                    },
                    notice: None,
                    withdraw_notice_ids: Vec::new(),
                    route_exhaustion: Some(RouteExhaustionRecord {
                        role: "implementer".to_owned(),
                        harness: "claude".to_owned(),
                        route: route.to_owned(),
                        reason: "quota".to_owned(),
                        reset_at,
                        marked_at: now,
                    }),
                    event: (
                        NewEvent {
                            repo: repo.to_owned(),
                            event_type: "lane_exited".to_owned(),
                            issue: Some(issue),
                            pr: None,
                            payload_json: "{}".to_owned(),
                            created_at: now,
                        },
                        WatchEvent::BecameReady {
                            repo: repo.to_owned(),
                            issue,
                            ts_unix: now,
                        },
                    ),
                })
            })
            .await
    };
    let marks = async || -> Vec<(String, Option<i64>)> {
        let marks = store.list_active_route_exhaustions(now).await.unwrap();
        marks.into_iter().map(|m| (m.route, m.reset_at)).collect()
    };
    let sql = async |sql: &'static str| {
        let run = store.write_tx(move |tx| Ok(tx.execute(sql, [])?));
        run.await.unwrap();
    };

    store.upsert_repo(make_repo(repo)).await.unwrap();
    for issue in 1..=5 {
        let id = format!("exit-{issue}");
        let lane = starting_lane(&id, repo, issue, 1);
        store.insert_lane(lane).await.unwrap();
    }

    sql("CREATE TRIGGER refuse_events BEFORE INSERT ON events
         BEGIN SELECT RAISE(ABORT, 'refused'); END")
    .await;
    assert!(commit_exit(1, "route:a", Some(now + 60)).await.is_err());
    let lane = store.get_lane("exit-1").await.unwrap().unwrap();
    assert_eq!((lane.state, marks().await), (LaneState::Starting, vec![]));
    sql("DROP TRIGGER refuse_events").await;

    for (issue, reset_at, stored) in [
        (1, Some(now + 60), Some(now + 60)),
        (2, Some(now + 600), Some(now + 600)),
        (3, Some(now + 60), Some(now + 600)),
        (4, None, None),
        (5, Some(now + 60), None),
    ] {
        let (lane, ..) = commit_exit(issue, "route:a", reset_at).await.unwrap();
        assert_eq!(lane.state, LaneState::Exited);
        assert_eq!(marks().await, [("route:a".to_owned(), stored)], "{issue}");
    }
    assert!(commit_exit(1, "route:b", None).await.is_err());
    assert_eq!(marks().await.len(), 1);
}

#[tokio::test]
async fn alert_prefix_matching_respects_binary_bounds_and_filters() {
    let store = TempStore::open().unwrap();
    let alerts = [
        ("admin:ÿ", "acme/app", None, 2),
        ("admin:ÿ:detail", "acme/app", Some(3), 1),
        ("admin:ÿ:other", "acme/other", None, 1),
        ("admin:Ā", "acme/app", None, 2),
        ("Admin:ÿ", "acme/app", None, 2),
        ("admin:\u{10ffff}detail", "acme/app", None, 2),
        ("admin;", "acme/app", None, 2),
        ("\u{d7ff}note", "acme/app", None, 2),
        ("\u{e000}", "acme/app", None, 2),
        ("\u{10ffff}\u{10ffff}", "acme/app", None, 2),
        ("nul\0detail", "acme/app", None, 2),
        ("nul", "acme/app", None, 2),
    ];
    store
        .write_tx(move |tx| {
            for (fingerprint, repo, resolved, created) in alerts {
                tx.execute(
                    "INSERT INTO alerts (
                         fingerprint, repo, lifecycle, kind, commit_sha, checks_json,
                         resolved_at, created_at, updated_at
                     ) VALUES (?1, ?2, 'health', 'infrastructure', '', '{}', ?3, ?4, ?4)",
                    rusqlite::params![fingerprint, repo, resolved, created],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    for (prefix, repo, include_resolved) in [
        ("admin:ÿ", Some("acme/app"), false),
        ("admin:ÿ", None, true),
        ("admin:\u{10ffff}", None, true),
        ("\u{d7ff}", None, true),
        ("\u{10ffff}", None, true),
        ("nul\0", None, true),
        ("", None, true),
    ] {
        let mut expected: Vec<_> = alerts
            .iter()
            .filter(|(key, slug, resolved, _)| {
                key.starts_with(prefix)
                    && repo.is_none_or(|repo| repo == *slug)
                    && (include_resolved || resolved.is_none())
            })
            .map(|(key, _, _, created)| (*created, *key))
            .collect();
        expected.sort_unstable();
        let rows = store
            .list_alerts_by_prefix(repo, prefix, include_resolved)
            .await
            .unwrap();
        let actual: Vec<_> = rows
            .iter()
            .map(|row| (row.created_at, row.fingerprint.as_str()))
            .collect();
        assert_eq!(actual, expected, "prefix {prefix:?}");
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn atomic_lane_reservation_capability_update_parked_at_and_webhook_delete() {
    let s = TempStore::open().unwrap();
    s.upsert_repo(make_repo("org/app")).await.unwrap();
    let mk = |id: &str, issue: u64, acct: LaneAccount, cap: Option<&str>| {
        foreman_store::lanes::LaneReservation {
            attempt_id: id.into(),
            issue,
            route: "default".into(),
            account: acct,
            role: None,
            skill: None,
            role_selection: None,
            workspace_path: Some(format!("/ws/{issue}")),
            capability_id: cap.map(Into::into),
            started_at: 1_000,
            workflow_grants: Vec::new(),
        }
    };

    let b1 = vec![
        mk("a1", 10, LaneAccount::Primary, None),
        mk("a2", 11, LaneAccount::Routed, Some("c0")),
    ];
    let rows = s
        .reserve_lanes_atomic("org/app", b1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (rows.len(), rows[0].attempt_num, rows[1].attempt_num),
        (2, 1, 1)
    );
    assert!(!s.get_lane("a2").await.unwrap().unwrap().spawn_attempted);
    s.mark_lane_spawn_attempted("a2").await.unwrap();
    s.record_lane_process("a2", 4343, Some(77), 4400)
        .await
        .unwrap();
    let spawning = s.get_lane("a2").await.unwrap().unwrap();
    assert_eq!(
        (
            spawning.state,
            spawning.spawn_attempted,
            spawning.pid,
            spawning.start_time_ns,
            spawning.port_base
        ),
        (LaneState::Starting, true, Some(4343), Some(77), Some(4400))
    );
    assert!(matches!(
        s.mark_lane_spawn_attempted("a2").await,
        Err(StoreError::LaneProcessRecorded { pid: 4343, .. })
    ));
    let uncharged = LaneTransition::RetiredWithoutProcess {
        ended_at: 1_200,
        exit_cause: "daemon_restart_before_spawn".into(),
    };
    assert!(matches!(
        s.transition_lane("a2", uncharged).await,
        Err(StoreError::InvalidLaneTransition { .. })
    ));
    assert_eq!(s.get_lane("a2").await.unwrap().unwrap().pid, Some(4343));
    s.clear_lane_process("a2").await.unwrap();
    s.mark_lane_spawn_attempted("a2").await.unwrap();
    let cleared = s.get_lane("a2").await.unwrap().unwrap();
    assert_eq!((cleared.pid, cleared.start_time_ns), (None, None));

    let dup = vec![
        mk("da", 20, LaneAccount::Primary, None),
        mk("db", 20, LaneAccount::Primary, None),
    ];
    assert!(matches!(
        s.reserve_lanes_atomic("org/app", dup).await,
        Err(StoreError::InvalidValue { .. })
    ));

    let clash = vec![
        mk("new", 12, LaneAccount::Primary, None),
        mk("clash", 10, LaneAccount::Primary, None),
    ];
    let c = s
        .reserve_lanes_atomic("org/app", clash)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        (c.issue, c.existing_attempt_id.as_str(), c.existing_state),
        (10, "a1", LaneState::Starting)
    );
    assert!(s.get_lane("new").await.unwrap().is_none());

    let u = s
        .update_lane_capability(
            "a1",
            LaneBindingUpdate {
                capability: FieldUpdate::Set(LaneCapability::of_token("c1", "token-1", 60)),
                port_base: FieldUpdate::Set(4200),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (u.capability_id.as_deref(), u.port_base),
        (Some("c1"), Some(4200))
    );
    let u2 = s
        .update_lane_capability(
            "a1",
            LaneBindingUpdate {
                capability: FieldUpdate::Clear,
                port_base: FieldUpdate::Keep,
            },
        )
        .await
        .unwrap();
    assert_eq!((u2.capability_id, u2.port_base), (None, Some(4200)));
    let u3 = s
        .update_lane_capability(
            "a1",
            LaneBindingUpdate {
                capability: FieldUpdate::Keep,
                port_base: FieldUpdate::Clear,
            },
        )
        .await
        .unwrap();
    assert_eq!((u3.capability_id, u3.port_base), (None, None));
    assert!(matches!(
        s.update_lane_capability("missing", Default::default())
            .await,
        Err(StoreError::NotFound { .. })
    ));

    assert!(matches!(
        s.transition_lane_at(
            "a1",
            LaneTransition::ParkedArmed {
                pr_number: Some(77)
            },
            1_500
        )
        .await,
        Err(StoreError::InvalidLaneTransition { .. })
    ));
    assert!(matches!(
        s.transition_lane_at(
            "missing",
            LaneTransition::ParkedArmed {
                pr_number: Some(77)
            },
            1_500
        )
        .await,
        Err(StoreError::NotFound { .. })
    ));
    let run = LaneTransition::Running {
        pid: Some(4242),
        start_time_ns: Some(99),
        thread_id: None,
    };
    s.transition_lane("a1", run.clone()).await.unwrap();
    s.update_lane_capability(
        "a1",
        LaneBindingUpdate {
            capability: FieldUpdate::Set(LaneCapability::of_token("cap-gen-1", "token", 60)),
            port_base: FieldUpdate::Keep,
        },
    )
    .await
    .unwrap();
    let route_a1 = s.get_lane("a1").await.unwrap().unwrap().route;
    let update = LaneThreadIdUpdate {
        attempt_id: "a1",
        thread_id: "agy-conv-matched",
        expected_route: &route_a1,
        expected_pid: 4242,
        expected_capability_id: "cap-gen-1",
    };
    for bad_tid in ["", "--flag", "../etc/passwd", "bad space"] {
        assert!(matches!(
            s.update_lane_thread_id_if_matches(LaneThreadIdUpdate {
                thread_id: bad_tid,
                ..update
            })
            .await,
            Err(StoreError::InvalidValue { .. })
        ));
    }
    assert!(s.update_lane_thread_id_if_matches(update).await.unwrap());
    assert_eq!(
        s.get_lane("a1")
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("agy-conv-matched")
    );
    let stale = LaneThreadIdUpdate {
        thread_id: "stale-tid",
        ..update
    };
    for rejected in [
        LaneThreadIdUpdate {
            expected_capability_id: "cap-gen-0",
            ..stale
        },
        LaneThreadIdUpdate {
            expected_pid: 9999,
            ..stale
        },
        LaneThreadIdUpdate {
            expected_route: "other-route",
            ..stale
        },
    ] {
        assert!(!s.update_lane_thread_id_if_matches(rejected).await.unwrap());
    }
    assert_eq!(
        s.get_lane("a1")
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("agy-conv-matched")
    );
    let parked = s
        .transition_lane_at(
            "a1",
            LaneTransition::ParkedArmed {
                pr_number: Some(77),
            },
            1_500,
        )
        .await
        .unwrap();
    assert_eq!(parked.ended_at, Some(1_500));
    assert!(
        s.update_lane_thread_id_if_matches(LaneThreadIdUpdate {
            thread_id: "late-tid",
            ..update
        })
        .await
        .unwrap()
    );
    let resumed = s
        .transition_lane(
            "a1",
            LaneTransition::Resuming {
                pid: None,
                start_time_ns: None,
                thread_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.ended_at, None);
    assert!(
        !s.update_lane_thread_id_if_matches(LaneThreadIdUpdate {
            thread_id: "too-late-tid",
            ..update
        })
        .await
        .unwrap()
    );
    assert_eq!(
        s.get_lane("a1")
            .await
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("late-tid")
    );
    s.transition_lane("a1", run).await.unwrap();
    assert_eq!(
        s.transition_lane_at(
            "a1",
            LaneTransition::ParkedArmed {
                pr_number: Some(77)
            },
            1_600
        )
        .await
        .unwrap()
        .ended_at,
        Some(1_600)
    );
    let merged = s
        .transition_lane(
            "a1",
            LaneTransition::Merged {
                pr_number: Some(77),
                ended_at: 2_500,
            },
        )
        .await
        .unwrap();
    assert_eq!(merged.ended_at, Some(2_500));

    s.transition_lane(
        "a2",
        LaneTransition::Exited {
            exit_cause: Some("done".into()),
            ended_at: 1_800,
            pr_number: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        s.mark_lane_spawn_attempted("a2").await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Exited,
            ..
        })
    ));
    assert!(matches!(
        s.record_lane_process("a2", 1, None, 4400).await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Exited,
            ..
        })
    ));
    let after_process = LaneTransition::RetiredWithoutProcess {
        ended_at: 1_850,
        exit_cause: "spawn_failed: late".into(),
    };
    assert!(matches!(
        s.transition_lane("a2", after_process).await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Exited,
            to: LaneState::Retired,
            ..
        })
    ));
    let retired = s
        .transition_lane("a2", LaneTransition::Retired { ended_at: 1_900 })
        .await
        .unwrap();
    assert_eq!(
        (retired.exit_cause.as_deref(), retired.retirement),
        (Some("done"), Some(LaneRetirement::Closed))
    );
    assert!(matches!(
        s.update_lane_capability("a2", Default::default()).await,
        Err(StoreError::InvalidLaneTransition {
            from: LaneState::Retired,
            ..
        })
    ));
    assert!(
        !s.update_lane_thread_id_if_matches(LaneThreadIdUpdate {
            attempt_id: "a2",
            thread_id: "valid-tid",
            expected_route: "default",
            expected_pid: 4343,
            expected_capability_id: "c0",
        })
        .await
        .unwrap()
    );
    let retry = s
        .reserve_lanes_atomic("org/app", vec![mk("a2-r2", 11, LaneAccount::Routed, None)])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry[0].attempt_num, 2);
    let never_started = s
        .transition_lane(
            "a2-r2",
            LaneTransition::RetiredWithoutProcess {
                ended_at: 2_100,
                exit_cause: "workspace_provision_failed: denied".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (
            never_started.state,
            never_started.exit_cause.as_deref(),
            never_started.retirement
        ),
        (
            LaneState::Retired,
            Some("workspace_provision_failed: denied"),
            Some(LaneRetirement::WithoutProcess)
        )
    );

    let all = s.list_lanes_for_repo("org/app").await.unwrap();
    let ids: Vec<&str> = all.iter().map(|l| l.attempt_id.as_str()).collect();
    assert_eq!(ids, vec!["a1", "a2", "a2-r2"]);

    assert!(
        s.record_webhook_delivery("d1", Some("org/app"), "push", 2_000)
            .await
            .unwrap()
    );
    assert!(s.delete_webhook_delivery("d1").await.unwrap());
    assert!(!s.delete_webhook_delivery("d1").await.unwrap());
    assert!(
        s.record_webhook_delivery("d1", Some("org/app"), "push", 2_005)
            .await
            .unwrap()
    );
    s.shutdown().await.unwrap();
}

#[tokio::test]
async fn watch_projection_and_events_commit_together_across_concurrent_writes_and_reopen() {
    let mut store = TempStore::open().unwrap();
    let now = 1_700_000_000;
    let repo = "org/app";
    let ready = move |issue| WatchEvent::BecameReady {
        repo: repo.into(),
        issue,
        ts_unix: now,
    };

    let seed = store
        .reconcile_watch_state_with_events(repo, now, |old: Option<u64>| {
            assert_eq!(old, None);
            (1, Vec::new())
        })
        .await
        .unwrap();
    assert!(seed.is_empty());

    let invalid = store
        .reconcile_watch_state_with_events(repo, now, move |old: Option<u64>| {
            assert_eq!(old, Some(1));
            (2, vec![ready(42), ready(u64::MAX)])
        })
        .await;
    assert!(invalid.is_err());
    assert!(
        store
            .query_events_since(Some(repo), 0, 10)
            .await
            .unwrap()
            .is_empty()
    );

    let observe =
        move |old: Option<u64>| (2, (old == Some(1)).then(|| ready(42)).into_iter().collect());
    let (a, b) = tokio::join!(
        store.reconcile_watch_state_with_events("Org/App", now, observe),
        store.reconcile_watch_state_with_events(repo, now, observe),
    );
    let [a, b] = [a.unwrap(), b.unwrap()];
    assert_eq!(a.len() + b.len(), 1);
    store.reopen().await.unwrap();
    assert!(
        store
            .reconcile_watch_state_with_events(repo, now, observe)
            .await
            .unwrap()
            .is_empty()
    );
    let recorded = store.query_events_since(Some(repo), 0, 10).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].issue, Some(42));
    assert_eq!(recorded[0].event_type, "became_ready");
}
