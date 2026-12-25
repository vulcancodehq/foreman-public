use foreman_protocol::{LaneState, NoticeKind};
use foreman_store::lanes::{
    LaneBindingUpdate, LaneCapability, RoutePersistUpdate, SpawnedLaneActivation,
};
use foreman_store::test_support::{TempStore, make_pull, make_repo, new_generation, starting_lane};
use foreman_store::{
    DepartingProcess, FieldUpdate, LaneRecord, LaneTransition, NewEvent, NoticeRecord,
    PortLeaseRecord, PrFilesUpdate, StoreError, StoredCommitCheck, StoredMainHealthCommit,
};
use std::sync::mpsc;
use tokio::sync::oneshot;

#[tokio::test]
async fn committing_a_resumed_or_retired_lane_acknowledges_its_issue_notices()
-> Result<(), StoreError> {
    let store = TempStore::open()?;
    let repo = "acme/app";
    store.upsert_repo(make_repo(repo)).await?;
    for (issue, state) in [(1, LaneState::Resuming), (2, LaneState::Exited)] {
        let id = format!("lane-{issue}");
        let mut lane = starting_lane(&id, repo, issue, 1);
        lane.state = state;
        let now = lane.started_at + 1;
        store.insert_lane(lane).await?;
        let notices = [
            ("notice", NoticeKind::Warning, true),
            ("wake", NoticeKind::Stall, true),
            (
                "founder-notice:blocked-step",
                NoticeKind::ActionRequired,
                false,
            ),
        ];
        for (prefix, kind, _) in notices {
            store
                .upsert_notice(NoticeRecord {
                    notice_id: format!("{prefix}-{issue}"),
                    repo: repo.to_owned(),
                    kind,
                    message: "fixture notice".to_owned(),
                    issue: Some(issue),
                    pr: None,
                    acknowledged: false,
                    created_at: now,
                    updated_at: now,
                })
                .await?;
        }
        if state == LaneState::Resuming {
            store
                .activate_spawned_lane_with_event(
                    SpawnedLaneActivation {
                        generation: new_generation(now * 1000),
                        pid: 12,
                        start_time_ns: Some(34),
                        capability: LaneCapability::of_token("cap", "token", now + 60),
                        route_update: None,
                        lease: PortLeaseRecord {
                            slot: 0,
                            attempt_id: id.clone(),
                            port_base: 51_000,
                            port_count: 16,
                            leased_at: foreman_store::format_rfc3339_utc(now + 1),
                        },
                    },
                    NewEvent {
                        repo: repo.to_owned(),
                        event_type: "lane_resumed".to_owned(),
                        issue: Some(issue),
                        pr: None,
                        payload_json: "{}".to_owned(),
                        created_at: now + 1,
                    },
                    now + 1,
                )
                .await?;
        } else {
            store
                .transition_lane(&id, LaneTransition::Retired { ended_at: now + 1 })
                .await?;
        }
        for (prefix, _, acknowledged) in notices {
            let notice = store.get_notice(&format!("{prefix}-{issue}")).await?;
            assert_eq!(
                notice.map(|n| (n.acknowledged, n.updated_at)),
                Some((acknowledged, now + i64::from(acknowledged))),
                "{state:?} {prefix}"
            );
        }
    }
    store.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parking_rolls_back_process_lease_and_event_on_failure() {
    let store = TempStore::open().unwrap();
    let repo = "acme/app";
    store.upsert_repo(make_repo(repo)).await.unwrap();
    let mut before = starting_lane("a1", repo, 1, 1);
    before.state = LaneState::Resuming;
    before.pid = Some(42);
    before.start_time_ns = Some(77);
    before.port_base = Some(51000);
    before.spawn_attempted = true;
    store.insert_lane(before.clone()).await.unwrap();
    let now = before.started_at + 1;
    let lease = PortLeaseRecord {
        slot: 0,
        attempt_id: before.attempt_id.clone(),
        port_base: before.port_base.unwrap(),
        port_count: 16,
        leased_at: foreman_store::format_rfc3339_utc(now),
    };
    store.upsert_port_lease(lease.clone()).await.unwrap();
    let park = |transition| {
        store.transition_lane_with_event(
            "a1",
            transition,
            NewEvent {
                repo: repo.into(),
                event_type: "lane_parked_armed".into(),
                issue: Some(1),
                pr: Some(52),
                payload_json: "{}".into(),
                created_at: now,
            },
            now,
        )
    };
    let parked = LaneTransition::ParkedArmed {
        pr_number: Some(52),
    };
    let departing = LaneTransition::ParkedArmedWithDepartingProcess {
        pr_number: Some(52),
        parked_at: now,
        released_ports: Vec::new(),
        departing: Some(DepartingProcess {
            pid: 42,
            start_time_ns: 77,
            port_base: lease.port_base,
            generation: Some(1),
        }),
    };
    for trigger in [
        "AFTER UPDATE OF ended_at ON lanes WHEN NEW.ended_at IS NOT NULL",
        "BEFORE INSERT ON events",
    ] {
        store
            .write_tx(move |tx| {
                tx.execute_batch(&format!(
                "CREATE TRIGGER reject_park {trigger} BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ))?;
                Ok(())
            })
            .await
            .unwrap();
        for transition in [&parked, &departing] {
            assert!(matches!(
                park(transition.clone()).await,
                Err(StoreError::Sqlite(_))
            ));
            assert_eq!(store.get_lane("a1").await.unwrap(), Some(before.clone()));
            assert_eq!(
                store.list_port_leases().await.unwrap(),
                std::slice::from_ref(&lease)
            );
            assert!(
                store
                    .list_departing_lane_processes()
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(store.latest_event_cursor().await.unwrap(), 0);
        }
        store
            .write_tx(|tx| {
                tx.execute_batch("DROP TRIGGER reject_park;")?;
                Ok(())
            })
            .await
            .unwrap();
    }
    let (parked, seq, _) = park(parked).await.unwrap();
    assert_eq!(
        parked,
        LaneRecord {
            state: LaneState::ParkedArmed,
            pr_number: Some(52),
            pid: None,
            start_time_ns: None,
            ended_at: Some(now),
            ..before
        }
    );
    assert!(store.list_port_leases().await.unwrap().is_empty());
    assert_eq!(store.latest_event_cursor().await.unwrap(), seq);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn spawned_lane_activation_commits_the_entire_generation_or_nothing() {
    let store = TempStore::open().unwrap();
    let repo = "acme/app";
    store.upsert_repo(make_repo(repo)).await.unwrap();
    store
        .insert_lane(starting_lane("a0", repo, 2, 1))
        .await
        .unwrap();
    let mut before = starting_lane("a1", repo, 1, 1);
    before.state = LaneState::Resuming;
    before.spawn_attempted = true;
    before.thread_id = Some("old-thread".into());
    store.insert_lane(before.clone()).await.unwrap();
    let lease = PortLeaseRecord {
        slot: 2,
        attempt_id: before.attempt_id.clone(),
        port_base: 51032,
        port_count: 16,
        leased_at: foreman_store::format_rfc3339_utc(before.started_at),
    };
    let activation = |lease| SpawnedLaneActivation {
        generation: new_generation(before.started_at * 1000),
        lease,
        pid: 42,
        start_time_ns: Some(77),
        capability: LaneCapability::of_token("cap-2", "token-2", 9),
        route_update: Some(RoutePersistUpdate {
            route: "codex".into(),
            thread_id: FieldUpdate::Clear,
        }),
    };
    let invalid = PortLeaseRecord {
        port_count: 0,
        ..lease.clone()
    };
    assert!(
        store
            .activate_spawned_lane(activation(invalid))
            .await
            .is_err()
    );
    assert_eq!(store.get_lane("a1").await.unwrap(), Some(before.clone()));
    assert!(store.list_port_leases().await.unwrap().is_empty());

    let occupied_slot = PortLeaseRecord {
        attempt_id: "a0".into(),
        ..lease.clone()
    };
    let previous_binding = PortLeaseRecord {
        slot: 1,
        port_base: 51016,
        ..lease.clone()
    };
    let existing_leases = [previous_binding, occupied_slot];
    for existing in &existing_leases {
        store.upsert_port_lease(existing.clone()).await.unwrap();
    }
    let event = NewEvent {
        repo: repo.into(),
        event_type: "lane_resumed".into(),
        issue: Some(1),
        pr: None,
        payload_json: "{}".into(),
        created_at: before.started_at,
    };
    let activate = || {
        store.activate_spawned_lane_with_event(
            activation(lease.clone()),
            event.clone(),
            event.created_at,
        )
    };
    store
        .write_tx(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER reject_activation_event BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(activate().await, Err(StoreError::Sqlite(_))));
    assert_eq!(store.get_lane("a1").await.unwrap(), Some(before.clone()));
    assert_eq!(store.list_port_leases().await.unwrap(), existing_leases);
    assert_eq!(store.latest_event_cursor().await.unwrap(), 0);
    store
        .write_tx(|tx| {
            tx.execute_batch("DROP TRIGGER reject_activation_event;")?;
            Ok(())
        })
        .await
        .unwrap();
    let (activated, seq, _) = activate().await.unwrap();
    let running = activated.lane;
    assert_eq!(activated.generation, 1);
    assert_eq!(
        running,
        LaneRecord {
            state: LaneState::Running,
            pid: Some(42),
            start_time_ns: Some(77),
            port_base: Some(lease.port_base),
            capability_id: Some("cap-2".into()),
            token_sha256: Some(foreman_protocol::sha256_hex(b"token-2")),
            token_exp_unix: Some(9),
            route: "codex".into(),
            thread_id: None,
            ..before
        }
    );
    assert_eq!(store.get_lane("a1").await.unwrap(), Some(running));
    assert_eq!(store.latest_event_cursor().await.unwrap(), seq);
    assert_eq!(
        store.list_port_leases().await.unwrap(),
        std::slice::from_ref(&lease)
    );

    for existing in existing_leases {
        store.upsert_port_lease(existing).await.unwrap();
    }
    store.upsert_port_lease(lease.clone()).await.unwrap();
    assert_eq!(store.list_port_leases().await.unwrap(), [lease]);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn clearing_a_process_releases_only_its_port_lease() {
    let store = TempStore::open().unwrap();
    let repo = "acme/app";
    store.upsert_repo(make_repo(repo)).await.unwrap();
    let mut lane = starting_lane("a1", repo, 1, 1);
    lane.state = LaneState::Resuming;
    store.insert_lane(lane.clone()).await.unwrap();
    let lease = PortLeaseRecord {
        slot: 0,
        attempt_id: lane.attempt_id.clone(),
        port_base: 51000,
        port_count: 16,
        leased_at: foreman_store::format_rfc3339_utc(lane.started_at),
    };
    store.upsert_port_lease(lease.clone()).await.unwrap();
    for (port_base, expected) in [(51016, std::slice::from_ref(&lease)), (51000, &[][..])] {
        store
            .record_lane_process("a1", 42, Some(77), port_base)
            .await
            .unwrap();
        store.clear_lane_process("a1").await.unwrap();
        let lane = store.get_lane("a1").await.unwrap().unwrap();
        assert_eq!(
            (lane.pid, lane.start_time_ns, lane.port_base),
            (None, None, Some(port_base))
        );
        assert_eq!(store.list_port_leases().await.unwrap(), expected);
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshots_resolve_sidecar_rows_for_a_mixed_case_repo() {
    let store = TempStore::open().unwrap();
    let repo = "Acme/App";
    for record in [make_repo("acme/app"), make_repo(repo)] {
        store.upsert_repo(record).await.unwrap();
    }
    let pull = make_pull(repo, 52, "head", "base");
    let files = vec!["src/service.rs".to_owned()];
    let commits = vec![StoredMainHealthCommit {
        oid: "base".into(),
        checks: vec![StoredCommitCheck {
            name: "CI".into(),
            state: "SUCCESS".into(),
            ..StoredCommitCheck::default()
        }],
    }];
    store.upsert_pull(pull.clone()).await.unwrap();
    store
        .set_pr_files(PrFilesUpdate {
            repo,
            pr_number: pull.number,
            head_sha: &pull.head_sha,
            files: files.clone(),
            updated_at: pull.updated_at,
        })
        .await
        .unwrap();
    store
        .replace_main_health_commits(repo, commits.clone())
        .await
        .unwrap();
    let timestamps = store
        .observe_open_pulls(repo, vec![pull.clone()], pull.updated_at)
        .await
        .unwrap();

    let snapshot = store.load_repo_snapshot_tx(repo, vec![]).await.unwrap();
    assert_eq!(snapshot.repo.repo, repo);
    assert_eq!(snapshot.pr_timestamps, timestamps);
    assert!(snapshot.pr_timestamps.contains_key(&pull.number));
    for plan in [
        snapshot.plan,
        store.load_repo_plan_rows(repo).await.unwrap(),
    ] {
        assert_eq!(plan.pulls, std::slice::from_ref(&pull));
        let cached = plan.pr_files.get(&pull.number).unwrap();
        assert_eq!((&cached.head_sha, &cached.files), (&pull.head_sha, &files));
        assert_eq!(plan.main_commits.as_deref(), Some(commits.as_slice()));
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_snapshot_cursor_matches_its_lanes_notices_and_pulls() {
    let store = TempStore::open().unwrap();
    let repo = "acme/app";
    let record = make_repo(repo);
    let pull = make_pull(repo, 52, "head", "base");
    let lane = starting_lane("a1", repo, 1, 1);
    let now = lane.started_at;
    let notice = NoticeRecord {
        notice_id: "notice-1".into(),
        repo: repo.into(),
        kind: NoticeKind::Info,
        message: "Ready".into(),
        issue: Some(1),
        pr: None,
        acknowledged: false,
        created_at: now,
        updated_at: now,
    };
    store.upsert_repo(record.clone()).await.unwrap();
    store.upsert_pull(pull.clone()).await.unwrap();
    store.insert_lane(lane.clone()).await.unwrap();
    let ((), seq, _) = store
        .upsert_notice_with_event(
            notice.clone(),
            NewEvent {
                repo: repo.into(),
                event_type: "notice_emitted".into(),
                issue: None,
                pr: None,
                payload_json: "{}".into(),
                created_at: now,
            },
            now,
        )
        .await
        .unwrap();

    let old = store.load_repo_snapshot_tx(repo, vec![]).await.unwrap();
    let (read_started, wait_for_read) = oneshot::channel();
    let (write_committed, wait_for_commit) = mpsc::channel();
    let reader = tokio::spawn({
        let store = store.store().clone();
        async move {
            store
                .read_tx(move |tx| {
                    let read_lane_and_cursor = || {
                        tx.query_row(
                            "SELECT state, (SELECT COALESCE(MAX(seq), 0) FROM events)
                         FROM lanes WHERE attempt_id = 'a1'",
                            [],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                        )
                    };
                    let first = read_lane_and_cursor()?;
                    read_started.send(()).unwrap();
                    wait_for_commit.recv().unwrap();
                    Ok([first, read_lane_and_cursor()?])
                })
                .await
                .unwrap()
        }
    });
    wait_for_read.await.unwrap();
    store
        .write_tx(|tx| {
            tx.execute_batch(
                "UPDATE lanes SET state = 'exited';
             UPDATE notices SET acknowledged = 1;
             UPDATE pulls SET state = 'closed';
             INSERT INTO events (repo, event_type, payload_json, created_at)
                 SELECT repo, 'lane_exited', '{}', created_at FROM events;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    write_committed.send(()).unwrap();
    let [first, second] = reader.await.unwrap();
    assert_eq!(first, ("starting".to_owned(), seq));
    assert_eq!(second, first);
    assert_eq!(old.event_cursor, seq);
    assert_eq!(old.repo, record);
    assert_eq!(old.plan.lanes, [lane]);
    assert_eq!(old.plan.pulls, [pull]);
    assert_eq!(old.open_notices, [notice]);

    let new = store.load_repo_snapshot_tx(repo, vec![]).await.unwrap();
    assert_eq!(new.event_cursor, seq + 1);
    assert_eq!(new.plan.lanes[0].state, LaneState::Exited);
    assert_eq!(new.plan.pulls[0].state, "closed");
    assert!(new.open_notices.is_empty());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_token_digest_is_kept_only_while_its_lane_is_live_and_the_capability_unrevoked() {
    const TOKEN: &str = "v1.fixture-claims.fixture-signature";
    const EXP: i64 = 1_700_003_600;
    enum End {
        Transition(LaneTransition),
        Revoke,
        QueueRevocation,
        Clear,
    }
    let departing = DepartingProcess {
        pid: 9,
        start_time_ns: 1,
        port_base: 51_000,
        generation: None,
    };
    let ends = [
        End::Transition(LaneTransition::Exited {
            exit_cause: None,
            ended_at: 2,
            pr_number: None,
        }),
        End::Transition(LaneTransition::ParkedArmed { pr_number: Some(1) }),
        End::Transition(LaneTransition::ParkedArmedWithDepartingProcess {
            pr_number: Some(1),
            parked_at: 2,
            released_ports: Vec::new(),
            departing: Some(departing),
        }),
        End::Transition(LaneTransition::Merged {
            pr_number: Some(1),
            ended_at: 2,
        }),
        End::Transition(LaneTransition::Retired { ended_at: 2 }),
        End::Revoke,
        End::QueueRevocation,
        End::Clear,
    ];
    let store = TempStore::open().unwrap();
    store.upsert_repo(make_repo("acme/app")).await.unwrap();
    let digest = Some(foreman_protocol::sha256_hex(TOKEN.as_bytes()));
    let start = async |id: &str, issue: u64| {
        let lane = LaneRecord {
            capability_id: None,
            ..starting_lane(id, "acme/app", issue, 1)
        };
        store.insert_lane(lane).await.unwrap();
        let capability = LaneCapability::of_token(format!("cap-{id}"), TOKEN, EXP);
        store
            .mark_lane_spawn_with_capability(id, Some(capability))
            .await
            .unwrap();
        store.mark_lane_spawn_attempted(id).await.unwrap();
        let running = LaneTransition::Running {
            pid: Some(9),
            start_time_ns: Some(1),
            thread_id: None,
        };
        let lane = store.transition_lane(id, running).await.unwrap();
        assert_eq!(
            (lane.token_sha256, lane.token_exp_unix),
            (digest.clone(), Some(EXP))
        );
    };
    start("bystander", 100).await;
    for (index, end) in ends.into_iter().enumerate() {
        let (id, cap) = (format!("a{index}"), format!("cap-a{index}"));
        start(&id, index as u64 + 1).await;
        let kept_id = match end {
            End::Transition(transition) => {
                store.transition_lane(&id, transition).await.unwrap();
                true
            }
            End::Revoke => {
                store.record_capability_revocation(&cap, EXP).await.unwrap();
                true
            }
            End::QueueRevocation => {
                store.enqueue_pending_revocation(&cap, EXP).await.unwrap();
                true
            }
            End::Clear => {
                let update = LaneBindingUpdate {
                    capability: FieldUpdate::Clear,
                    ..Default::default()
                };
                store.update_lane_capability(&id, update).await.unwrap();
                false
            }
        };
        let lane = store.get_lane(&id).await.unwrap().unwrap();
        assert_eq!(
            (lane.token_sha256, lane.token_exp_unix),
            (None, None),
            "{index}"
        );
        assert_eq!(lane.capability_id, kept_id.then_some(cap), "{index}");
    }
    let bystander = store.get_lane("bystander").await.unwrap().unwrap();
    assert_eq!(bystander.token_sha256, digest);
    let shown = serde_json::to_string(&bystander).unwrap();
    assert!(!shown.contains("token"), "{shown}");

    let dump: Vec<String> = store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT * FROM lanes")?;
            let columns = statement.column_count();
            let mut rows = statement.query([])?;
            let mut values = Vec::new();
            while let Some(row) = rows.next()? {
                for column in 0..columns {
                    values.push(format!("{:?}", row.get_ref(column)?));
                }
            }
            Ok(values)
        })
        .await
        .unwrap();
    assert!(dump.iter().all(|value| !value.contains("fixture")));
    store.shutdown().await.unwrap();
}
