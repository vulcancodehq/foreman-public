use foreman_protocol::observability::{
    CaptureStatus, GenerationExitCode, GenerationOutcome, GenerationRole, GenerationSummary,
    ParkDisposition, StartFailureStage, StreamMetrics,
};
use foreman_protocol::{LaneState, NoticeKind};
use foreman_store::lanes::{LaneCapability, SpawnedLaneActivation};
use foreman_store::test_support::{TempStore, make_repo, new_generation, starting_lane};
use foreman_store::{
    ActivatedLane, CaptureResult, DepartingProcess, GenerationExit, GenerationFilter,
    GenerationPosition, LaneDetailItem, LaneLogUse, LaneTelemetry, LaneTransition, NewFinding,
    NewLaneGeneration, NoticeRecord, PortLeaseRecord, StoreError,
};

const REPO: &str = "acme/app";
const T0_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;

async fn store_with_lanes(ids: &[&str]) -> TempStore {
    let store = TempStore::open().unwrap();
    store.upsert_repo(make_repo(REPO)).await.unwrap();
    for (issue, id) in (1..).zip(ids) {
        let lane = starting_lane(id, REPO, issue, 1);
        store.insert_lane(lane).await.unwrap();
    }
    store
}

fn activation(id: &str, pid: u32, generation: NewLaneGeneration) -> SpawnedLaneActivation {
    SpawnedLaneActivation {
        generation,
        lease: PortLeaseRecord {
            slot: pid as u16,
            attempt_id: id.into(),
            port_base: 51_000 + 16 * pid as u16,
            port_count: 16,
            leased_at: foreman_store::format_rfc3339_utc(T0_MS / 1000),
        },
        pid,
        start_time_ns: Some(i64::from(pid)),
        capability: LaneCapability::of_token(format!("cap-{pid}"), "token", T0_MS),
        route_update: None,
    }
}

async fn activate(store: &TempStore, id: &str, pid: u32, started_at_ms: i64) -> u32 {
    activated(store, id, pid, started_at_ms).await.generation
}

async fn activated(store: &TempStore, id: &str, pid: u32, started_at_ms: i64) -> ActivatedLane {
    let activation = activation(id, pid, new_generation(started_at_ms));
    store.activate_spawned_lane(activation).await.unwrap()
}

fn exit(generation: u32, ended_at_ms: i64) -> GenerationExit {
    GenerationExit {
        generation,
        exit_code: GenerationExitCode::Zero,
        ended_at_ms: Some(ended_at_ms),
        duration_ms: Some(1234),
        first_observed_pr_ms: Some(900),
        outcome: Some(GenerationOutcome::Completed),
        exit_cause: Some("exited(0)".into()),
        rounds_reported: Some(0),
        followups_count: None,
        metrics: StreamMetrics::default(),
    }
}

async fn park(store: &TempStore, id: &str, exits: Vec<GenerationExit>) {
    let parked = LaneTransition::ParkedArmed { pr_number: Some(5) }.ending(exits);
    store.transition_lane(id, parked).await.unwrap();
}

async fn generations(store: &TempStore, id: &str) -> Vec<GenerationSummary> {
    let (_, items) = store.lane_detail(id, None, 100).await.unwrap().unwrap();
    items
        .into_iter()
        .filter_map(|item| match item {
            LaneDetailItem::Generation(row) => Some(*row),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn only_a_committed_activation_allocates_a_generation() {
    let store = store_with_lanes(&["a1"]).await;
    store.mark_lane_spawn_attempted("a1").await.unwrap();
    let mut rejected = activation("a1", 1, new_generation(T0_MS));
    rejected.lease.port_count = 0;
    assert!(store.activate_spawned_lane(rejected).await.is_err());
    assert!(generations(&store, "a1").await.is_empty());

    assert_eq!(activate(&store, "a1", 1, T0_MS).await, 1);
    park(&store, "a1", vec![exit(1, T0_MS + 5)]).await;

    store.begin_lane_resume("a1", None).await.unwrap();
    store.mark_lane_spawn_attempted("a1").await.unwrap();
    let restored = LaneTransition::ParkedArmed { pr_number: None }
        .with_telemetry(LaneTelemetry::StartFailed(StartFailureStage::Spawn));
    let lane = store.transition_lane("a1", restored).await.unwrap();
    assert_eq!(
        (lane.state, lane.exit_cause),
        (LaneState::ParkedArmed, None)
    );
    let (summary, _) = store.lane_detail("a1", None, 0).await.unwrap().unwrap();
    assert_eq!(
        summary.last_start_failure_stage,
        Some(StartFailureStage::Spawn)
    );
    assert_eq!(generations(&store, "a1").await.len(), 1);

    store.begin_lane_resume("a1", None).await.unwrap();
    assert_eq!(activate(&store, "a1", 2, T0_MS + 10).await, 2);
    let (summary, _) = store.lane_detail("a1", None, 0).await.unwrap().unwrap();
    assert_eq!(summary.last_start_failure_stage, None);
    let rows = generations(&store, "a1").await;
    assert_eq!(rows[0].capture_status, CaptureStatus::Active);
    assert_eq!(
        (rows[0].rounds_reported, rows[1].rounds_reported),
        (None, Some(0))
    );
}

#[tokio::test]
async fn a_late_departing_exit_settles_only_its_own_generation_once() {
    let store = store_with_lanes(&["a1"]).await;
    activate(&store, "a1", 1, T0_MS).await;
    let departing = DepartingProcess {
        pid: 1,
        start_time_ns: 1,
        port_base: 51_016,
        generation: Some(1),
    };
    let parked = LaneTransition::ParkedArmedWithDepartingProcess {
        pr_number: Some(5),
        parked_at: T0_MS / 1000,
        released_ports: Vec::new(),
        departing: Some(departing),
    };
    store.transition_lane("a1", parked).await.unwrap();
    assert_eq!(
        store.list_departing_lane_processes().await.unwrap(),
        [("a1".to_owned(), departing)]
    );
    store.begin_lane_resume("a1", None).await.unwrap();
    activate(&store, "a1", 2, T0_MS + 10).await;

    for ended_at in [T0_MS + 20, T0_MS + 30] {
        store
            .release_departed_generations("a1", vec![51_016], vec![exit(1, ended_at)])
            .await
            .unwrap();
    }
    assert!(
        store
            .list_departing_lane_processes()
            .await
            .unwrap()
            .is_empty()
    );
    let ended: Vec<_> = generations(&store, "a1")
        .await
        .into_iter()
        .map(|row| (row.generation, row.ended_at_ms, row.exit_code))
        .collect();
    assert_eq!(
        ended,
        [
            (2, None, None),
            (1, Some(T0_MS + 20), Some(GenerationExitCode::Zero))
        ]
    );
}

#[tokio::test]
async fn only_a_committed_park_gives_its_own_generation_a_disposition() {
    use ParkDisposition::{AutoParked, ManualParked};

    let store = store_with_lanes(&["a1"]).await;
    let seen = async || {
        let rows = generations(&store, "a1").await.into_iter();
        rows.map(|row| (row.park_disposition, row.exit_cause, row.outcome))
            .collect::<Vec<_>>()
    };
    let parked = |disposition| {
        LaneTransition::ParkedArmed { pr_number: Some(5) }
            .with_telemetry(LaneTelemetry::Parked(disposition))
    };
    let killed = |generation, cause: Option<&str>| GenerationExit {
        exit_code: GenerationExitCode::Nonzero,
        outcome: None,
        exit_cause: cause.map(str::to_owned),
        ..exit(generation, T0_MS)
    };
    let settle = async |exit| {
        store
            .release_departed_generations("a1", Vec::new(), vec![exit])
            .await
            .unwrap();
    };

    activate(&store, "a1", 1, T0_MS).await;
    assert_eq!(seen().await, [(None, None, None)]);
    store
        .transition_lane("a1", parked(AutoParked))
        .await
        .unwrap();
    assert_eq!(seen().await, [(Some(AutoParked), None, None)]);
    let refused = store.transition_lane("a1", parked(ManualParked)).await;
    assert!(refused.is_err());

    store.begin_lane_resume("a1", None).await.unwrap();
    activate(&store, "a1", 2, T0_MS).await;
    settle(killed(1, Some("exited(143)"))).await;
    let first = (Some(AutoParked), Some("exited(143)".to_owned()), None);
    assert_eq!(seen().await, [(None, None, None), first.clone()]);

    store
        .transition_lane("a1", parked(ManualParked))
        .await
        .unwrap();
    settle(exit(2, T0_MS)).await;
    let cause = Some("exited(0)".to_owned());
    let second = (
        Some(ManualParked),
        cause,
        Some(GenerationOutcome::Completed),
    );
    assert_eq!(seen().await, [second.clone(), first.clone()]);

    store.begin_lane_resume("a1", None).await.unwrap();
    activate(&store, "a1", 3, T0_MS).await;
    let replaced = LaneTransition::Exited {
        exit_cause: None,
        ended_at: T0_MS / 1000,
        pr_number: None,
    };
    store.transition_lane("a1", replaced).await.unwrap();
    store.begin_lane_resume("a1", None).await.unwrap();
    activate(&store, "a1", 4, T0_MS).await;
    let forged = Some("auto_parked;manual_parked;exited(143)");
    settle(killed(3, forged)).await;
    let third = (None, Some("exited(143)".to_owned()), None);
    assert_eq!(seen().await, [(None, None, None), third, second, first]);
}

#[tokio::test]
async fn a_park_marks_only_the_newest_generation_of_a_reused_process_id() {
    for start_time_ns in [None, Some(7)] {
        let store = store_with_lanes(&["a1"]).await;
        let launched = || SpawnedLaneActivation {
            start_time_ns,
            ..activation("a1", 1, new_generation(T0_MS))
        };
        store.activate_spawned_lane(launched()).await.unwrap();
        let exited = LaneTransition::Exited {
            exit_cause: None,
            ended_at: T0_MS / 1000,
            pr_number: None,
        };
        store.transition_lane("a1", exited).await.unwrap();
        store.begin_lane_resume("a1", None).await.unwrap();
        store.activate_spawned_lane(launched()).await.unwrap();
        let parked = LaneTransition::ParkedArmed { pr_number: Some(5) }
            .with_telemetry(LaneTelemetry::Parked(ParkDisposition::ManualParked));
        store.transition_lane("a1", parked).await.unwrap();
        let rows = generations(&store, "a1").await;
        let seen = [&rows[0], &rows[1]].map(|row| (row.generation, row.park_disposition));
        let expected = [(2, Some(ParkDisposition::ManualParked)), (1, None)];
        assert_eq!(seen, expected, "{start_time_ns:?}");
    }
}

#[tokio::test]
async fn only_a_transition_that_parks_the_lane_records_a_disposition() {
    let ended_at = T0_MS / 1000;
    let exited = || LaneTransition::Exited {
        exit_cause: Some("exited(143)".into()),
        ended_at,
        pr_number: None,
    };
    let auto = LaneTelemetry::Parked(ParkDisposition::AutoParked);
    let failed = LaneTelemetry::StartFailed(StartFailureStage::Spawn);
    let store = store_with_lanes(&["a1"]).await;
    activate(&store, "a1", 1, T0_MS).await;
    let running = store.get_lane("a1").await.unwrap();
    let merged = LaneTransition::Merged {
        pr_number: Some(5),
        ended_at,
    };
    for transition in [
        exited().with_telemetry(auto.clone()),
        exited()
            .with_telemetry(failed.clone())
            .with_telemetry(auto.clone()),
        exited()
            .with_telemetry(auto.clone())
            .with_telemetry(failed.clone()),
        exited()
            .with_telemetry(auto.clone())
            .ending(vec![exit(1, T0_MS)]),
        merged.with_telemetry(auto.clone()),
        LaneTransition::Retired { ended_at }.with_telemetry(auto.clone()),
    ] {
        let refused = store.transition_lane("a1", transition.clone()).await;
        assert!(
            matches!(refused, Err(StoreError::InvalidValue { .. })),
            "{transition:?}: {refused:?}"
        );
        assert_eq!(store.get_lane("a1").await.unwrap(), running);
        let row = &generations(&store, "a1").await[0];
        assert_eq!((row.park_disposition, row.exit_code), (None, None));
    }

    let parked = || LaneTransition::ParkedArmed { pr_number: Some(5) };
    let real = parked().with_telemetry(failed.clone()).with_telemetry(auto);
    store.transition_lane("a1", real).await.unwrap();
    store.begin_lane_resume("a1", None).await.unwrap();
    activate(&store, "a1", 2, T0_MS).await;
    store.transition_lane("a1", exited()).await.unwrap();
    store.begin_lane_resume("a1", None).await.unwrap();
    let rollback = parked().with_telemetry(failed);
    store.transition_lane("a1", rollback).await.unwrap();
    let rows = generations(&store, "a1").await;
    assert_eq!(rows[0].park_disposition, None);
    assert_eq!(rows[1].park_disposition, Some(ParkDisposition::AutoParked));
}

#[tokio::test]
async fn a_restart_interrupts_open_captures_and_finds_the_running_generation() {
    let store = store_with_lanes(&["a1", "a2"]).await;
    activate(&store, "a1", 1, T0_MS).await;
    activate(&store, "a2", 2, T0_MS).await;
    let complete = CaptureResult {
        status: CaptureStatus::Complete,
        bytes_captured: 7,
        bytes_dropped: 0,
    };
    let finish = || store.finish_generation_capture("a2", 1, complete);
    finish().await.unwrap();
    assert_eq!(store.interrupt_open_captures().await.unwrap(), 1);
    store
        .finish_generation_capture("a1", 1, complete)
        .await
        .unwrap();
    let interrupted = &generations(&store, "a1").await[0];
    assert_eq!(interrupted.capture_status, CaptureStatus::Interrupted);
    assert_eq!(
        (interrupted.ended_at_ms, interrupted.duration_ms),
        (None, None)
    );
    let captured = &generations(&store, "a2").await[0];
    assert_eq!(captured.capture_status, CaptureStatus::Complete);

    for (pid, start, expected) in [
        (1, Some(1), Some(1)),
        (1, Some(2), None),
        (3, Some(1), None),
    ] {
        let found = store.generation_of_process("a1", pid, start).await;
        assert_eq!(found.unwrap(), expected, "{pid} {start:?}");
    }
}

#[tokio::test]
async fn metrics_are_settled_once_and_keep_a_configured_window() {
    let measured = StreamMetrics {
        peak_input_tokens: Some(1),
        context_window_tokens: Some(200_000),
        compaction_count: Some(0),
        uncached_input_tokens: Some(3),
        cached_input_tokens: Some(4),
        cache_creation_input_tokens: Some(5),
        output_tokens: Some(i64::MAX as u64),
    };
    for (configured, stored) in [(None, 200_000), (Some(128_000), 128_000)] {
        let store = store_with_lanes(&["a1"]).await;
        let mut new = new_generation(T0_MS);
        new.context_window_tokens = configured;
        new.auto_compact_tokens = configured.map(|window| window / 2);
        let activation = activation("a1", 1, new);
        store.activate_spawned_lane(activation).await.unwrap();
        let running = &generations(&store, "a1").await[0];
        let limits = StreamMetrics {
            context_window_tokens: configured,
            ..StreamMetrics::default()
        };
        assert_eq!(running.metrics, limits);

        let mut first = exit(1, T0_MS + 5);
        first.metrics = measured;
        let again = exit(1, T0_MS + 9);
        park(&store, "a1", vec![first, again]).await;
        let settled = &generations(&store, "a1").await[0];
        let expected = StreamMetrics {
            context_window_tokens: Some(stored),
            ..measured
        };
        assert_eq!(settled.metrics, expected);
        assert_eq!(settled.auto_compact_tokens, configured.map(|w| w / 2));
    }
}

#[tokio::test]
async fn listing_filters_before_limiting_and_pages_stably_through_equal_timestamps() {
    let ids: Vec<String> = (0..205).map(|n| format!("a{n:03}")).collect();
    let store = store_with_lanes(&ids.iter().map(String::as_str).collect::<Vec<_>>()).await;
    for (pid, id) in (1..).zip(&ids) {
        let mut new = new_generation(T0_MS + i64::from(pid / 100));
        if pid % 2 == 0 {
            new.role = Some(GenerationRole::Designer);
        }
        let activation = activation(id, pid, new);
        store.activate_spawned_lane(activation).await.unwrap();
    }
    let list = async |filter: &GenerationFilter, cutoff, after, limit| {
        store
            .list_lane_generations(filter.clone(), cutoff, after, limit)
            .await
            .unwrap()
    };
    let all = GenerationFilter::default();
    let (mut seen, mut after) = (Vec::new(), None);
    loop {
        let page = list(&all, T0_MS + 100, after, 50).await;
        let Some(last) = page.last() else { break };
        after = Some(GenerationPosition {
            started_at_ms: last.started_at_ms,
            attempt_id: last.attempt_id.clone(),
            generation: last.generation,
        });
        seen.extend(
            page.into_iter()
                .map(|row| (row.started_at_ms, row.attempt_id)),
        );
    }
    let mut expected = seen.clone();
    expected.sort_by(|a, b| b.cmp(a));
    expected.dedup();
    assert_eq!((seen.len(), &seen), (205, &expected));

    let designer = GenerationFilter {
        role: Some(GenerationRole::Designer),
        ..all.clone()
    };
    assert_eq!(list(&designer, T0_MS + 100, None, 200).await.len(), 102);
    assert_eq!(list(&all, T0_MS, None, 200).await.len(), 99);
    for (filter, expected) in [
        (
            GenerationFilter {
                issue: Some(3),
                ..all.clone()
            },
            1,
        ),
        (
            GenerationFilter {
                pr: Some(3),
                ..all.clone()
            },
            0,
        ),
        (
            GenerationFilter {
                repo: Some("acme/other".into()),
                ..all.clone()
            },
            0,
        ),
        (
            GenerationFilter {
                attempt_id: Some("a007".into()),
                ..all.clone()
            },
            1,
        ),
        (
            GenerationFilter {
                since_ms: Some(T0_MS + 2),
                ..all.clone()
            },
            6,
        ),
    ] {
        let rows = list(&filter, T0_MS + 100, None, 200).await;
        assert_eq!(rows.len(), expected, "{filter:?}");
    }
}

#[tokio::test]
async fn lane_detail_continues_across_generations_findings_and_notices() {
    let store = store_with_lanes(&["a1", "a2"]).await;
    for pid in 1..=2 {
        activate(&store, "a1", pid, T0_MS).await;
        park(&store, "a1", vec![exit(pid, T0_MS)]).await;
        store.begin_lane_resume("a1", None).await.unwrap();
    }
    for (issue, message) in [(1, "first"), (2, "other lane"), (1, "second")] {
        let finding = NewFinding {
            repo: REPO.into(),
            issue: Some(issue),
            category: "lane".into(),
            message: message.into(),
            created_at: "2026-12-24T00:00:00Z".into(),
        };
        store.insert_finding_if_unique(finding).await.unwrap();
    }
    for (id, issue) in [("n1", 1), ("n2", 1), ("n3", 2)] {
        let notice = NoticeRecord {
            notice_id: id.into(),
            repo: REPO.into(),
            kind: NoticeKind::Warning,
            message: "m".into(),
            issue: Some(issue),
            pr: None,
            acknowledged: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_notice(notice).await.unwrap();
    }
    for limit in [1, 2, 100] {
        let (mut seen, mut after) = (Vec::new(), None);
        loop {
            let (_, items) = store
                .lane_detail("a1", after, limit)
                .await
                .unwrap()
                .unwrap();
            let Some(last) = items.last() else { break };
            after = Some(last.position());
            seen.extend(items.iter().map(|item| match item {
                LaneDetailItem::Generation(row) => format!("g{}", row.generation),
                LaneDetailItem::Finding(row) => row.message.clone(),
                LaneDetailItem::Notice(row) => row.notice_id.clone(),
            }));
        }
        assert_eq!(seen, ["g2", "g1", "first", "second", "n1", "n2"], "{limit}");
    }
    assert!(store.lane_detail("gone", None, 1).await.unwrap().is_none());
}

#[tokio::test]
async fn retention_spares_lanes_in_use_and_never_resets_ordinals() {
    let store = store_with_lanes(&["running", "parked", "departing"]).await;
    for (pid, id) in (1..).zip(["running", "parked", "departing"]) {
        activate(&store, id, pid, T0_MS).await;
        let result = CaptureResult {
            status: CaptureStatus::Complete,
            bytes_captured: 1,
            bytes_dropped: 0,
        };
        store
            .finish_generation_capture(id, 1, result)
            .await
            .unwrap();
    }
    park(&store, "parked", vec![exit(1, T0_MS + HOUR_MS)]).await;
    park(&store, "departing", Vec::new()).await;

    let ids = ["running", "parked", "departing", "unknown"].map(String::from);
    let usage = store.lane_log_use(ids.to_vec()).await.unwrap();
    assert_eq!(usage.len(), 3);
    assert_eq!(usage["running"], LaneLogUse::InUse);
    assert_eq!(usage["departing"], LaneLogUse::InUse);
    let completed = |at_ms, next_generation| LaneLogUse::Completed {
        at_ms,
        next_generation,
    };
    assert_eq!(usage["parked"], completed(T0_MS + HOUR_MS, 2));

    store.mark_lane_log_pruned("parked").await.unwrap();
    let pruned = &generations(&store, "parked").await[0];
    assert_eq!(pruned.capture_status, CaptureStatus::Pruned);
    assert_eq!(pruned.log_file, None);

    for (cutoff, expected) in [(T0_MS + HOUR_MS, 0), (T0_MS + HOUR_MS + 1, 1)] {
        let deleted = store.prune_lane_generations(cutoff, 10).await.unwrap();
        assert_eq!(deleted, expected);
    }
    assert!(generations(&store, "parked").await.is_empty());
    let usage = store.lane_log_use(vec!["parked".into()]).await.unwrap();
    assert_eq!(usage["parked"], completed(T0_MS, 2));
    assert_eq!(generations(&store, "running").await.len(), 1);
    for (pid, id, pruned_through) in [(9, "parked", Some(1)), (10, "departing", None)] {
        store.begin_lane_resume(id, None).await.unwrap();
        let resumed = activated(&store, id, pid, T0_MS).await;
        assert_eq!(resumed.generation, 2, "{id}");
        assert_eq!(resumed.pruned_through, pruned_through, "{id}");
    }
}

#[tokio::test]
async fn a_log_is_in_use_only_while_a_run_or_its_capture_is_open() {
    let store = store_with_lanes(&["capturing"]).await;
    let mut legacy = starting_lane("legacy", REPO, 9, 1);
    legacy.state = LaneState::Exited;
    legacy.ended_at = Some(T0_MS / 1000 + 60);
    store.insert_lane(legacy).await.unwrap();
    activate(&store, "capturing", 1, T0_MS).await;
    park(&store, "capturing", vec![exit(1, T0_MS + 5)]).await;

    let ids = || vec!["capturing".to_owned(), "legacy".to_owned()];
    let usage = store.lane_log_use(ids()).await.unwrap();
    assert_eq!(usage["capturing"], LaneLogUse::InUse);
    let completed = |at_ms, next_generation| LaneLogUse::Completed {
        at_ms,
        next_generation,
    };
    assert_eq!(usage["legacy"], completed(T0_MS + 60_000, 1));

    let result = CaptureResult {
        status: CaptureStatus::Complete,
        bytes_captured: 1,
        bytes_dropped: 0,
    };
    store
        .finish_generation_capture("capturing", 1, result)
        .await
        .unwrap();
    let usage = store.lane_log_use(ids()).await.unwrap();
    assert_eq!(usage["capturing"], completed(T0_MS + 5, 2));
}
