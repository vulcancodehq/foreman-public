use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use foreman_protocol::{IssueRelationKind, LaneAccount, LaneState, MergeableLocal};
use foreman_store::test_support::{TempStore, make_pull, make_relation, make_repo, starting_lane};
use foreman_store::{
    LaneTransition, NewEvent, PullMergeStatusUpdate, Store, StoreConfig, StoreError,
};
use tokio::sync::Barrier;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn thirty_writers_and_thirty_readers_soak_zero_sqlite_busy() {
    const NUM_WRITERS: usize = 30;
    const NUM_READERS: usize = 30;
    const ITERS_PER_WRITER: usize = 15;
    const SHARED_WEBHOOK_ROUNDS: usize = 5;

    let store = TempStore::open_with_config(StoreConfig {
        reader_pool_size: 16,
        writer_queue_capacity: 2048,
        ..StoreConfig::default()
    })
    .unwrap();

    let mut repo = make_repo("org/soak");
    repo.checkout_path = Some("/tmp/soak".to_owned());
    repo.default_sha = Some("base000".to_owned());
    repo.last_sync_at = Some(1_700_000_000);
    store.upsert_repo(repo).await.unwrap();

    let seed_relations: Vec<_> = (2..=32u64)
        .map(|i| make_relation(i / 2, i, IssueRelationKind::SubIssue))
        .collect();
    store
        .replace_issue_relations("org/soak", seed_relations)
        .await
        .unwrap();

    let start_barrier = Arc::new(Barrier::new(NUM_WRITERS + NUM_READERS));
    let writers_done = Arc::new(AtomicBool::new(false));
    let shared_webhook_wins = Arc::new(AtomicUsize::new(0));
    let total_reads = Arc::new(AtomicUsize::new(0));

    let mut writer_handles = Vec::with_capacity(NUM_WRITERS);
    for writer_id in 0..NUM_WRITERS {
        let store = store.clone();
        let barrier = Arc::clone(&start_barrier);
        let wins = Arc::clone(&shared_webhook_wins);
        writer_handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let base_ts = 1_700_100_000i64 + (writer_id as i64) * 1000;

            let attempt_id = format!("soak-lane-{writer_id}");
            let mut lane = starting_lane(&attempt_id, "org/soak", (writer_id as u64) + 100, 1);
            lane.account = if writer_id % 2 == 0 {
                LaneAccount::Primary
            } else {
                LaneAccount::Routed
            };
            lane.workspace_path = None;
            lane.port_base = Some(4000 + writer_id as u16);
            lane.capability_id = None;
            lane.started_at = base_ts;
            store.insert_lane(lane).await?;

            store
                .transition_lane(
                    &attempt_id,
                    LaneTransition::Running {
                        pid: Some(10_000 + writer_id as u32),
                        start_time_ns: Some(base_ts * 1_000_000_000),
                        thread_id: Some(format!("t-{writer_id}")),
                    },
                )
                .await?;

            let pr_num = (writer_id as u64) + 1000;
            let mut pr = make_pull("org/soak", pr_num, &format!("head-{writer_id}"), "base000");
            pr.merge_base_sha = Some("base000".to_owned());
            pr.branch = format!("feat/{writer_id}");
            pr.auto_merge = true;
            pr.closing_issues = vec![(writer_id as u64) + 100];
            pr.updated_at = base_ts;
            store.upsert_pull(pr).await?;

            for iter in 0..ITERS_PER_WRITER {
                let ts = base_ts + iter as i64;

                store
                    .append_event_and_prune(
                        NewEvent {
                            repo: "org/soak".to_owned(),
                            event_type: "soak_tick".to_owned(),
                            issue: Some((writer_id as u64) + 100),
                            pr: Some(pr_num),
                            payload_json: format!(r#"{{"w":{writer_id},"i":{iter}}}"#),
                            created_at: ts,
                        },
                        ts,
                    )
                    .await?;

                let mergeable = if iter % 2 == 0 {
                    MergeableLocal::Clean
                } else {
                    MergeableLocal::Conflicting
                };
                store
                    .update_pull_merge_status(PullMergeStatusUpdate {
                        repo: "org/soak",
                        pr: pr_num,
                        mergeable,
                        conflicting_files: if mergeable == MergeableLocal::Conflicting {
                            Some(vec!["src/conflict.rs".to_owned()])
                        } else {
                            None
                        },
                        merge_base_sha: None,
                        updated_at: ts,
                    })
                    .await?;

                let first = store
                    .record_webhook_delivery(
                        &format!("uniq-{writer_id}-{iter}"),
                        Some("org/soak"),
                        "check_run",
                        ts,
                    )
                    .await?;
                assert!(first, "unique webhook delivery must succeed once");

                if iter < SHARED_WEBHOOK_ROUNDS {
                    let won = store
                        .record_webhook_delivery(
                            &format!("shared-race-{iter}"),
                            Some("org/soak"),
                            "pull_request",
                            ts,
                        )
                        .await?;
                    if won {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            let parked = store
                .transition_lane(
                    &attempt_id,
                    LaneTransition::ParkedArmed {
                        pr_number: Some(pr_num),
                    },
                )
                .await?;
            assert_eq!(parked.pid, None);

            Ok::<(), StoreError>(())
        }));
    }

    let mut reader_handles = Vec::with_capacity(NUM_READERS);
    for reader_id in 0..NUM_READERS {
        let store = store.clone();
        let barrier = Arc::clone(&start_barrier);
        let done = Arc::clone(&writers_done);
        let reads = Arc::clone(&total_reads);
        reader_handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut cursor = 0i64;
            let mut local_reads = 0usize;

            while !done.load(Ordering::Acquire) || local_reads < 10 {
                let events = store
                    .query_events_since(Some("org/soak"), cursor, 50)
                    .await?;
                if let Some(last) = events.last() {
                    assert!(last.seq > cursor);
                    cursor = last.seq;
                }

                let _active = store.list_active_lanes(Some("org/soak")).await?;
                let tree = store.descendants_under("org/soak", 1).await?;
                assert_eq!(tree.len(), 31);

                let _pr = store
                    .get_pull("org/soak", ((reader_id % NUM_WRITERS) as u64) + 1000)
                    .await?;

                local_reads += 1;
                reads.fetch_add(4, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
            Ok::<(), StoreError>(())
        }));
    }

    for handle in writer_handles {
        handle.await.unwrap().unwrap();
    }
    writers_done.store(true, Ordering::Release);

    for handle in reader_handles {
        handle.await.unwrap().unwrap();
    }

    assert!(total_reads.load(Ordering::Relaxed) >= NUM_READERS * 40);

    let lanes = store.list_active_lanes(Some("org/soak")).await.unwrap();
    assert_eq!(lanes.len(), NUM_WRITERS);
    assert!(
        lanes
            .iter()
            .all(|l| l.state == LaneState::ParkedArmed && l.pid.is_none())
    );

    let pulls = store.list_pulls("org/soak", Some("open")).await.unwrap();
    assert_eq!(pulls.len(), NUM_WRITERS);

    let all_events = store
        .query_events_since(Some("org/soak"), 0, NUM_WRITERS * ITERS_PER_WRITER + 10)
        .await
        .unwrap();
    assert_eq!(all_events.len(), NUM_WRITERS * ITERS_PER_WRITER);

    assert_eq!(
        shared_webhook_wins.load(Ordering::Relaxed),
        SHARED_WEBHOOK_ROUNDS
    );

    store.shutdown().await.unwrap();
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graceful_shutdown_drains_in_flight_writes_and_rejects_post_shutdown_ops() {
    let mut store = TempStore::open_with_config(StoreConfig {
        reader_pool_size: 4,
        writer_queue_capacity: 256,
        ..StoreConfig::default()
    })
    .unwrap();

    let (gate_entered_tx, gate_entered_rx) = tokio::sync::oneshot::channel();
    let (release_gate_tx, release_gate_rx) = std::sync::mpsc::channel::<()>();

    let blocker_store = store.clone();
    let blocker = tokio::spawn(async move {
        blocker_store
            .write_conn(move |_conn| {
                let _ = gate_entered_tx.send(());
                let _ = release_gate_rx.recv();
                Ok(())
            })
            .await
    });

    gate_entered_rx.await.unwrap();

    const IN_FLIGHT_WRITES: usize = 50;
    let mut queued_writes = Vec::with_capacity(IN_FLIGHT_WRITES);
    for i in 0..IN_FLIGHT_WRITES {
        let ts = 1_700_000_000 + i as i64;
        let mut write = Box::pin(store.append_event_and_prune(
            NewEvent {
                repo: "org/drain".to_owned(),
                event_type: "in_flight".to_owned(),
                issue: Some(i as u64),
                pr: None,
                payload_json: format!(r#"{{"i":{i}}}"#),
                created_at: ts,
            },
            ts,
        ));
        assert!(poll_once(write.as_mut()).is_pending());
        queued_writes.push(write);
    }
    let mut shutdown = Box::pin(store.shutdown());
    assert!(poll_once(shutdown.as_mut()).is_pending());

    release_gate_tx.send(()).unwrap();
    shutdown.await.unwrap();
    blocker.await.unwrap().unwrap();
    for write in queued_writes {
        write.await.unwrap();
    }

    store.shutdown().await.unwrap();

    assert!(matches!(
        store.write_conn(|_| Ok(())).await,
        Err(StoreError::WriterClosed)
    ));
    assert!(matches!(
        store.query_events_since(None, 0, 10).await,
        Err(StoreError::ReaderPoolClosed)
    ));

    store.reopen().await.unwrap();
    let persisted = store
        .query_events_since(Some("org/drain"), 0, 100)
        .await
        .unwrap();
    assert_eq!(persisted.len(), IN_FLIGHT_WRITES);
    store.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_shutdown_mid_send_and_mid_drain_resumes_cleanly() {
    let store_a = TempStore::open_with_config(StoreConfig {
        reader_pool_size: 2,
        writer_queue_capacity: 1,
        ..StoreConfig::default()
    })
    .unwrap();

    let (gate_entered_tx, gate_entered_rx) = tokio::sync::oneshot::channel();
    let (release_gate_tx, release_gate_rx) = std::sync::mpsc::channel::<()>();
    let blocker_a = {
        let s = store_a.clone();
        tokio::spawn(async move {
            s.write_conn(move |_conn| {
                let _ = gate_entered_tx.send(());
                let _ = release_gate_rx.recv();
                Ok(())
            })
            .await
        })
    };
    gate_entered_rx.await.unwrap();

    let mut queued_write = pin!(store_a.append_event_and_prune(
        NewEvent {
            repo: "org/cancel".to_owned(),
            event_type: "queued_before_cancel".to_owned(),
            issue: Some(1),
            pr: None,
            payload_json: "{}".to_owned(),
            created_at: 1_700_000_001,
        },
        1_700_000_001,
    ));
    assert!(poll_once(queued_write.as_mut()).is_pending());

    let mut parked = pin!(store_a.write_conn(|_| Ok(())));
    assert!(poll_once(parked.as_mut()).is_pending());
    assert!(
        poll_once(pin!(store_a.shutdown())).is_pending(),
        "shutdown must suspend when bounded writer queue is full"
    );
    assert!(matches!(
        store_a.write_conn(|_| Ok(())).await,
        Err(StoreError::WriterClosed)
    ));
    assert!(store_a.query_events_since(None, 0, 10).await.is_ok());

    release_gate_tx.send(()).unwrap();
    blocker_a.await.unwrap().unwrap();
    queued_write.await.unwrap();
    store_a.shutdown().await.unwrap();
    assert!(matches!(parked.await, Err(StoreError::WriterClosed)));

    assert!(matches!(
        store_a.query_events_since(None, 0, 10).await,
        Err(StoreError::ReaderPoolClosed)
    ));

    let reopened_a = Store::open(store_a.path()).unwrap();
    let rows_a = reopened_a
        .query_events_since(Some("org/cancel"), 0, 10)
        .await
        .unwrap();
    assert_eq!(rows_a.len(), 1);
    reopened_a.shutdown().await.unwrap();

    let store_b = TempStore::open_with_config(StoreConfig {
        reader_pool_size: 2,
        writer_queue_capacity: 4,
        ..StoreConfig::default()
    })
    .unwrap();

    let (gate_b_entered_tx, gate_b_entered_rx) = tokio::sync::oneshot::channel();
    let (release_gate_b_tx, release_gate_b_rx) = std::sync::mpsc::channel::<()>();
    let blocker_b = {
        let s = store_b.clone();
        tokio::spawn(async move {
            s.write_conn(move |_conn| {
                let _ = gate_b_entered_tx.send(());
                let _ = release_gate_b_rx.recv();
                Ok(())
            })
            .await
        })
    };
    gate_b_entered_rx.await.unwrap();

    assert!(
        poll_once(pin!(store_b.shutdown())).is_pending(),
        "shutdown must suspend while writer thread is draining"
    );
    assert!(store_b.query_events_since(None, 0, 10).await.is_ok());

    release_gate_b_tx.send(()).unwrap();
    blocker_b.await.unwrap().unwrap();
    store_b.shutdown().await.unwrap();

    assert!(matches!(
        store_b.query_events_since(None, 0, 10).await,
        Err(StoreError::ReaderPoolClosed)
    ));
}
