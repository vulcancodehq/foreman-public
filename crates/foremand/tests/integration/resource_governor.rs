use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_protocol::{
    CapabilitySecret, ERR_CONCURRENCY_LIMIT, ERR_FORBIDDEN, ERR_SHUTTING_DOWN, GovernorStatusView,
    LaneState, MAX_CONTROL_FRAME_BYTES, PressureLevel, RpcRequest, SlotLeaseView, SlotStatusView,
    WatchEvent, write_json_frame,
};
use foreman_runtime::{HostPressureProbe, HostPressureSnapshot, RuntimeError, StaticPressureProbe};
use foreman_store::IssueRecord;
use foreman_test_support::{
    AtomicClock, FifoRendezvous, rpc_err, rpc_ok, rpc_ok_typed, wait_until_async,
};
use foremand::test_support::{MockTrackerClient, test_daemon_config};
use foremand::{Clock, ForemandBuilder, ForemandDaemon, InMemoryBrokerClient, PersistedWatchEvent};
use serde_json::json;
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use uuid::Uuid;

const BASE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const START_TS: i64 = 1_750_000_000;

async fn register_and_seed(daemon: &ForemandDaemon, repo: &str, issues: &[u64]) {
    let sock = daemon.socket_path();
    rpc_ok(
        sock,
        "repo.register",
        json!({
            "repo": repo,
            "default_branch": "main",
            "default_sha": BASE_SHA,
            "config_yaml": "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 10\n",
        }),
    )
    .await;

    let today = chrono::DateTime::<chrono::Utc>::from_timestamp(START_TS, 0)
        .unwrap()
        .format("%Y-%m-%dT00:00:00Z")
        .to_string();
    for &num in issues {
        let body = format!(
            "## Goal\nImplement #{num}.\n\n## Done when\n- [ ] Passes.\n\n\
             ## Out of scope\nNone.\n\n## Choices made\nDirect.\n\n## Foreman\n```yaml\n\
             lane:\n  base: {BASE_SHA}\n  refreshed_at: {today}\n  touches: [src/i_{num}.rs]\n```\n"
        );
        daemon
            .core()
            .store
            .upsert_issue(IssueRecord {
                repo: repo.to_ascii_lowercase(),
                number: num,
                state: "open".into(),
                issue_type: Some("Task".into()),
                title: format!("Issue #{num}"),
                body,
                labels: vec![
                    "area: core".into(),
                    "priority: p1".into(),
                    "spec: ready".into(),
                ],
                milestone: Some("v1".into()),
                foreman_block_json: None,
                updated_at: START_TS,
            })
            .await
            .unwrap();
    }
}

async fn recv_event_matching(
    rx: &mut broadcast::Receiver<PersistedWatchEvent>,
    pred: impl Fn(&WatchEvent) -> bool,
) -> WatchEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(ev) if pred(&ev.event) => return ev.event,
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("event channel closed unexpectedly: {err}"),
            }
        }
    })
    .await
    .expect("timed out waiting for matching WatchEvent")
}

#[tokio::test]
async fn global_lane_caps_parked_armed_accounting_and_repo_quotas() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    cfg.governor.max_lanes = 4;
    cfg.governor.max_active_coding = 2;

    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock)
        .with_pressure_probe(probe)
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    register_and_seed(&daemon, "acme/a", &[1, 2, 3, 4]).await;
    register_and_seed(&daemon, "acme/b", &[10, 11, 12, 13]).await;
    let sock = daemon.socket_path();

    let batch1 = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/a", "issues": [1, 2] }),
    )
    .await;
    let att_a1 = batch1["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let att_a2 = batch1["launched"][1]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let err = rpc_err(sock, "launch", json!({ "repo": "acme/b", "issues": [10] })).await;
    assert_eq!(err.code, ERR_CONCURRENCY_LIMIT);
    assert!(err.retry_at.is_some());

    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att_a1, "pr_number": 101 }),
    )
    .await;

    let batch2 = rpc_ok(sock, "launch", json!({ "repo": "acme/b", "issues": [10] })).await;
    let att_b10 = batch2["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let status = rpc_ok(sock, "status", json!({})).await;
    let gov: GovernorStatusView = serde_json::from_value(status["governor"].clone()).unwrap();
    assert_eq!(gov.active_lanes, 3);
    assert_eq!(gov.active_coding_lanes, 2);
    assert_eq!(gov.max_lanes, 4);
    assert_eq!(gov.max_active_coding, 2);

    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att_a2, "pr_number": 102 }),
    )
    .await;
    let _ = rpc_ok(sock, "launch", json!({ "repo": "acme/b", "issues": [11] })).await;

    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att_b10, "pr_number": 201 }),
    )
    .await;
    let err = rpc_err(sock, "launch", json!({ "repo": "acme/b", "issues": [12] })).await;
    assert_eq!(err.code, ERR_CONCURRENCY_LIMIT);

    rpc_ok(
        sock,
        "quota.set",
        json!({ "repo": "acme/a", "max_lanes": 2, "max_builds": 2, "weight": 3 }),
    )
    .await;
    rpc_ok(
        sock,
        "quota.set",
        json!({ "repo": "acme/b", "max_lanes": 2, "weight": 1 }),
    )
    .await;
    let qlist = rpc_ok(sock, "quota.list", json!({})).await;
    assert_eq!(qlist["quotas"].as_array().unwrap().len(), 2);

    let ranked = daemon
        .core()
        .governor
        .rank_repos_by_fairness(&["acme/b".into(), "acme/a".into()])
        .await
        .unwrap();
    assert_eq!(ranked, vec!["acme/a".to_owned(), "acme/b".to_owned()]);

    rpc_ok(
        sock,
        "stop",
        json!({ "repo": "acme/b", "issue": 11, "action": "kill" }),
    )
    .await;
    rpc_ok(
        sock,
        "stop",
        json!({ "attempt_id": att_b10, "action": "kill" }),
    )
    .await;
    let err = rpc_err(sock, "launch", json!({ "repo": "acme/a", "issues": [3] })).await;
    assert_eq!(err.code, ERR_CONCURRENCY_LIMIT);

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn pressure_transitions_gate_launch_and_resume_and_emit_events() {
    let dir = TempDir::new().unwrap();
    let cfg = test_daemon_config(dir.path(), None);

    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
        .with_pressure_probe(Arc::clone(&probe) as Arc<dyn HostPressureProbe>)
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    register_and_seed(&daemon, "acme/app", &[1, 2]).await;
    let sock = daemon.socket_path();
    let mut events = daemon.core().subscribe_events();

    let launched = rpc_ok(sock, "launch", json!({ "repo": "acme/app", "issues": [1] })).await;
    let att1 = launched["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att1, "pr_number": 50 }),
    )
    .await;

    clock.advance(5);
    probe.set_level(PressureLevel::Warn);
    daemon
        .core()
        .governor
        .poll_pressure(daemon.core())
        .await
        .unwrap();
    let ev = recv_event_matching(&mut events, |e| {
        matches!(
            e,
            WatchEvent::HostPressureChanged {
                level: PressureLevel::Warn,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        ev,
        WatchEvent::HostPressureChanged {
            level: PressureLevel::Warn,
            ..
        }
    ));
    assert!(!daemon.core().governor.should_suppress_background_sync());

    let launch_err = rpc_err(sock, "launch", json!({ "repo": "acme/app", "issues": [2] })).await;
    assert_eq!(launch_err.code, ERR_CONCURRENCY_LIMIT);
    assert!(launch_err.retry_at.is_some());

    let resumed = rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": att1, "reason": "review_changes_requested" }),
    )
    .await;
    assert_eq!(resumed["new_state"], "running");

    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att1, "pr_number": 50 }),
    )
    .await;
    clock.advance(5);
    probe.set_level(PressureLevel::Critical);
    daemon
        .core()
        .governor
        .poll_pressure(daemon.core())
        .await
        .unwrap();
    recv_event_matching(&mut events, |e| {
        matches!(
            e,
            WatchEvent::HostPressureChanged {
                level: PressureLevel::Critical,
                ..
            }
        )
    })
    .await;
    assert!(daemon.core().governor.should_suppress_background_sync());

    let launch_err = rpc_err(sock, "launch", json!({ "repo": "acme/app", "issues": [2] })).await;
    assert_eq!(launch_err.code, ERR_CONCURRENCY_LIMIT);
    let resume_err = rpc_err(
        sock,
        "resume",
        json!({ "attempt_id": att1, "reason": "conflict" }),
    )
    .await;
    assert_eq!(resume_err.code, ERR_CONCURRENCY_LIMIT);
    assert!(resume_err.retry_at.is_some());

    clock.advance(5);
    probe.set_level(PressureLevel::Normal);
    daemon
        .core()
        .governor
        .poll_pressure(daemon.core())
        .await
        .unwrap();
    recv_event_matching(&mut events, |e| {
        matches!(
            e,
            WatchEvent::HostPressureChanged {
                level: PressureLevel::Normal,
                ..
            }
        )
    })
    .await;
    assert!(!daemon.core().governor.should_suppress_background_sync());

    let ok_launch = rpc_ok(sock, "launch", json!({ "repo": "acme/app", "issues": [2] })).await;
    assert_eq!(ok_launch["launched"][0]["issue"], 2);

    let samples = daemon
        .core()
        .store
        .list_recent_host_pressure_samples(10)
        .await
        .unwrap();
    assert!(samples.len() >= 3);

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn cpu_pressure_confirms_entry_and_recovery_at_each_boundary() {
    use PressureLevel::{Critical, Normal, Warn};

    let dir = TempDir::new().unwrap();
    let cfg = test_daemon_config(dir.path(), None);
    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(Normal));
    let daemon = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock.clone())
        .with_pressure_probe(probe.clone())
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();
    register_and_seed(&daemon, "acme/app", &[]).await;
    let sock = daemon.socket_path();
    rpc_ok(
        sock,
        "slot.acquire",
        json!({ "kind": "build", "holder_id": "build-1", "lease_ttl_secs": 300 }),
    )
    .await;
    let core = daemon.core();
    let mut events = core.subscribe_events();
    let mut previous = Normal;

    for (load, expected) in [
        (17.0, Normal),
        (19.0, Normal),
        (17.0, Normal),
        (29.0, Normal),
        (31.0, Normal),
        (29.0, Normal),
        (31.0, Normal),
        (41.0, Normal),
        (43.0, Warn),
        (41.0, Warn),
        (43.0, Warn),
        (41.0, Warn),
        (42.0, Warn),
        (42.0, Warn),
        (42.0, Critical),
        (34.0, Critical),
        (33.0, Critical),
        (34.0, Critical),
        (33.0, Critical),
        (23.0, Critical),
        (33.0, Warn),
        (24.0, Warn),
        (25.0, Warn),
        (24.0, Warn),
        (24.0, Warn),
        (24.0, Normal),
    ] {
        clock.advance(5);
        probe.set(HostPressureSnapshot {
            cpu_load_1m: Some(load),
            cpu_cores: Some(12),
            ..HostPressureSnapshot::synthetic(Normal)
        });
        let snap = core.governor.poll_pressure(core).await.unwrap();
        assert_eq!(snap.level, expected, "load={load}");
        let transitions: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|item| match item.event {
                WatchEvent::HostPressureChanged { level, ts_unix, .. } => Some((level, ts_unix)),
                _ => None,
            })
            .collect();
        assert_eq!(
            transitions.as_slice(),
            (previous != expected)
                .then_some((expected, clock.get()))
                .as_slice(),
            "load={load}"
        );
        assert_eq!(
            core.governor
                .check_launch_admission("acme/app", 1)
                .await
                .is_ok(),
            expected == Normal
        );
        assert_eq!(
            core.governor
                .check_resume_admission("acme/app", "attempt", LaneState::ParkedArmed)
                .await
                .is_ok(),
            expected != Critical
        );
        if previous != expected {
            for op in ["status", "capacity.status"] {
                let result = rpc_ok(sock, op, json!({ "repo": "acme/app" })).await;
                let governor = &result["governor"];
                assert_eq!(governor["pressure"]["level"], json!(expected), "{op}");
                assert_eq!(governor["pressure"]["cpu_load_1m"], json!(load), "{op}");
                assert_eq!(governor["pressure"]["cpu_cores"], json!(12), "{op}");
                assert_eq!(governor["build_slots"]["active_count"], json!(1), "{op}");
            }
        }
        previous = expected;
    }

    daemon.shutdown().await.unwrap();
}

struct FalliblePressureProbe(Mutex<Option<HostPressureSnapshot>>);

impl HostPressureProbe for FalliblePressureProbe {
    fn sample(&self) -> Result<HostPressureSnapshot, RuntimeError> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| std::io::Error::other("pressure probe unavailable").into())
    }
}

#[tokio::test]
async fn missing_pressure_readings_keep_confirmed_cpu_pressure_and_apply_kernel_pressure() {
    use PressureLevel::{Critical, Normal, Warn};

    let dir = TempDir::new().unwrap();
    let cfg = test_daemon_config(dir.path(), None);
    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(FalliblePressureProbe(Mutex::new(Some(
        HostPressureSnapshot::synthetic(Normal),
    ))));
    let daemon = ForemandBuilder::new(cfg)
        .without_lifecycle()
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock.clone())
        .with_pressure_probe(probe.clone())
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();
    let core = daemon.core();
    let reading = |memory, cpu_load_1m| {
        Some(HostPressureSnapshot {
            cpu_load_1m,
            cpu_cores: Some(12),
            ..HostPressureSnapshot::synthetic(memory)
        })
    };
    let high = reading(Normal, Some(43.0));
    let low = reading(Normal, Some(0.0));

    for (sample, expected) in [
        (high.clone(), Normal),
        (high.clone(), Normal),
        (high, Critical),
        (low.clone(), Critical),
        (low.clone(), Critical),
        (None, Critical),
        (low.clone(), Critical),
        (low.clone(), Critical),
        (reading(Normal, None), Critical),
        (low.clone(), Critical),
        (low.clone(), Critical),
        (reading(Normal, Some(f64::NAN)), Critical),
        (low.clone(), Critical),
        (low.clone(), Critical),
        (reading(Normal, Some(f64::INFINITY)), Critical),
        (low.clone(), Critical),
        (low.clone(), Critical),
        (low, Normal),
        (reading(Critical, Some(f64::NAN)), Critical),
        (None, Critical),
        (reading(Warn, None), Warn),
        (reading(Normal, None), Normal),
    ] {
        let previous = core.governor.current_pressure();
        let has_sample = sample.is_some();
        let expected_load = sample
            .as_ref()
            .and_then(|snapshot| snapshot.cpu_load_1m)
            .filter(|load| load.is_finite());
        *probe.0.lock().unwrap() = sample;
        clock.advance(5);
        let result = core.governor.poll_pressure(core).await;
        if has_sample {
            assert_eq!(result.unwrap().cpu_load_1m, expected_load);
        } else {
            assert!(result.is_err());
            assert_eq!(core.governor.current_pressure(), previous);
        }
        assert_eq!(core.governor.pressure_level(), expected);
    }

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn cross_repo_route_exhaustion_and_automatic_failover() {
    let dir = TempDir::new().unwrap();
    let cfg = test_daemon_config(dir.path(), None);

    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
        .with_pressure_probe(probe)
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    register_and_seed(&daemon, "acme/a", &[1, 2, 3]).await;
    register_and_seed(&daemon, "acme/b", &[10, 11, 12]).await;
    let sock = daemon.socket_path();

    let r0 = rpc_ok(sock, "launch", json!({ "repo": "acme/a", "issues": [2] })).await;
    assert_eq!(r0["launched"][0]["route"], "claude");
    let att_resume = r0["launched"][0]["attempt_id"].as_str().unwrap().to_owned();
    rpc_ok(
        sock,
        "lane.park_armed",
        json!({ "attempt_id": att_resume, "pr_number": 77 }),
    )
    .await;

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "claude", "reason": "rate_limit_429", "retry_after_secs": 300 }),
    )
    .await;
    rpc_ok(
        sock,
        "resume",
        json!({ "attempt_id": att_resume, "reason": "conflict" }),
    )
    .await;
    let persisted_resumed = daemon
        .core()
        .store
        .get_lane(&att_resume)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted_resumed.route, "codex");

    let r1 = rpc_ok(sock, "launch", json!({ "repo": "acme/b", "issues": [10] })).await;
    assert_eq!(r1["launched"][0]["route"], "codex");
    assert_eq!(r1["launched"][0]["account"], "primary");

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "openrouter", "reason": "credit_exhausted", "retry_after_secs": 120 }),
    )
    .await;
    let routed_err = rpc_err(
        sock,
        "launch",
        json!({ "repo": "acme/a", "issues": [3], "account": "routed" }),
    )
    .await;
    assert_eq!(routed_err.code, ERR_CONCURRENCY_LIMIT);
    assert_eq!(routed_err.retry_at, Some(START_TS + 120));

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "codex", "reason": "quota_exceeded", "retry_after_secs": 180 }),
    )
    .await;
    let r_agy = rpc_ok(sock, "launch", json!({ "repo": "acme/b", "issues": [12] })).await;
    assert_eq!(r_agy["launched"][0]["route"], "agy");
    assert_eq!(r_agy["launched"][0]["account"], "primary");

    rpc_ok(
        sock,
        "route.exhaust",
        json!({ "route": "agy", "reason": "quota_exceeded", "retry_after_secs": 240 }),
    )
    .await;
    let err = rpc_err(sock, "launch", json!({ "repo": "acme/b", "issues": [11] })).await;
    assert_eq!(err.code, ERR_CONCURRENCY_LIMIT);
    assert_eq!(err.retry_at, Some(START_TS + 120));

    clock.advance(121);
    let r2 = rpc_ok(
        sock,
        "launch",
        json!({ "repo": "acme/a", "issues": [1], "route": "claude" }),
    )
    .await;
    assert_eq!(r2["launched"][0]["route"], "open-weights");
    assert_eq!(r2["launched"][0]["account"], "routed");

    let r3 = rpc_ok(sock, "launch", json!({ "repo": "acme/b", "issues": [11] })).await;
    assert_eq!(r3["launched"][0]["route"], "open-weights");
    assert_eq!(r3["launched"][0]["account"], "routed");

    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn build_semaphore_founder_lane_isolation_exit_cleanup_and_durable_port_leases() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    cfg.lane_socket_path = Some(dir.path().join("run/foremand-lane.sock"));
    cfg.governor.max_builds = 6;
    cfg.stop_running_lanes_on_shutdown = false;

    let secret = CapabilitySecret::new([0x5A; 32]);
    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));

    let daemon = ForemandBuilder::new(cfg.clone())
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(
            Arc::clone(&clock) as Arc<dyn Clock>,
        )))
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
        .with_pressure_probe(Arc::clone(&probe) as Arc<dyn HostPressureProbe>)
        .with_capability_secret(secret.clone())
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    register_and_seed(&daemon, "acme/app", &[1, 2, 3]).await;
    let sock = daemon.socket_path().to_path_buf();
    let lane_sock = daemon.lane_socket_path().unwrap().to_path_buf();

    let cap_fifo_a = FifoRendezvous::open(dir.path().join("cap-a.fifo")).unwrap();
    let cap_fifo_b = FifoRendezvous::open(dir.path().join("cap-b.fifo")).unwrap();
    let launch_a = rpc_ok(
        &sock,
        "launch",
        json!({
            "repo": "acme/app",
            "issues": [1],
            "command": "/bin/sh",
            "args": ["-c", format!(
                "printf '%s\\n' \"$FOREMAN_LANE_CAP\" > '{}' && exec sleep 60",
                cap_fifo_a.path().display()
            )]
        }),
    )
    .await;
    let launch_b = rpc_ok(
        &sock,
        "launch",
        json!({
            "repo": "acme/app",
            "issues": [2],
            "command": "/bin/sh",
            "args": ["-c", format!(
                "printf '%s\\n' \"$FOREMAN_LANE_CAP\" > '{}' && exec sleep 60",
                cap_fifo_b.path().display()
            )]
        }),
    )
    .await;
    let att_a = launch_a["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let att_b = launch_b["launched"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let port_a = launch_a["launched"][0]["port_base"].as_u64().unwrap() as u16;
    let port_b = launch_b["launched"][0]["port_base"].as_u64().unwrap() as u16;

    let cap_a = cap_fifo_a
        .read_line_async(Duration::from_secs(5))
        .await
        .expect("lane A capability over FIFO");
    let cap_b = cap_fifo_b
        .read_line_async(Duration::from_secs(5))
        .await
        .expect("lane B capability over FIFO");

    let leases = daemon.core().store.list_port_leases().await.unwrap();
    assert_eq!(leases.len(), 2);
    assert!(
        leases
            .iter()
            .any(|l| l.attempt_id == att_a && l.port_base == port_a)
    );
    assert!(
        leases
            .iter()
            .any(|l| l.attempt_id == att_b && l.port_base == port_b)
    );

    let lease_lane_a: SlotLeaseView = rpc_ok_typed(
        &lane_sock,
        "slot.acquire",
        json!({ "kind": "build", "capability": cap_a }),
    )
    .await;
    assert_eq!(lease_lane_a.holder_id, att_a);
    assert_eq!(lease_lane_a.repo.as_deref(), Some("acme/app"));

    let lease_lane_b: SlotLeaseView = rpc_ok_typed(
        &lane_sock,
        "slot.acquire",
        json!({ "kind": "build", "capability": cap_b }),
    )
    .await;
    assert_eq!(lease_lane_b.holder_id, att_b);

    let mut founder_leases = Vec::new();
    for i in 0..4 {
        let lease: SlotLeaseView = rpc_ok_typed(
            &sock,
            "slot.acquire",
            json!({ "kind": "build", "holder_id": format!("founder-{i}") }),
        )
        .await;
        founder_leases.push(lease);
    }

    let st: SlotStatusView = rpc_ok_typed(&sock, "slot.status", json!({ "kind": "build" })).await;
    assert_eq!(st.active_count, 6);
    assert_eq!(st.available_count, 0);
    assert_eq!(st.leases.len(), 6);

    let lane_st: SlotStatusView = rpc_ok_typed(
        &lane_sock,
        "slot.status",
        json!({ "kind": "build", "capability": cap_a }),
    )
    .await;
    assert_eq!(lane_st.active_count, 6);
    assert_eq!(lane_st.available_count, 0);
    assert_eq!(lane_st.leases.len(), 1);
    assert_eq!(lane_st.leases[0].holder_id, att_a);
    assert_eq!(lane_st.leases[0].lease_id, lease_lane_a.lease_id);

    rpc_ok(
        &sock,
        "slot.release",
        json!({ "lease_id": founder_leases[3].lease_id }),
    )
    .await;
    assert_eq!(
        rpc_err(
            &lane_sock,
            "slot.acquire",
            json!({ "kind": "build", "capability": cap_a })
        )
        .await
        .code,
        ERR_CONCURRENCY_LIMIT
    );
    founder_leases[3] = rpc_ok_typed(
        &sock,
        "slot.acquire",
        json!({ "kind": "build", "holder_id": "founder-3" }),
    )
    .await;

    assert_eq!(
        rpc_err(
            &lane_sock,
            "slot.heartbeat",
            json!({ "lease_id": lease_lane_b.lease_id, "capability": cap_a })
        )
        .await
        .code,
        ERR_FORBIDDEN
    );
    assert_eq!(
        rpc_err(
            &lane_sock,
            "slot.release",
            json!({ "lease_id": lease_lane_b.lease_id, "capability": cap_a })
        )
        .await
        .code,
        ERR_FORBIDDEN
    );
    assert_eq!(
        rpc_err(
            &lane_sock,
            "slot.acquire",
            json!({ "kind": "build", "holder_id": att_b, "capability": cap_a })
        )
        .await
        .code,
        ERR_FORBIDDEN
    );
    assert_eq!(
        rpc_err(
            &lane_sock,
            "quota.set",
            json!({ "repo": "acme/app", "max_lanes": 99 })
        )
        .await
        .code,
        ERR_FORBIDDEN
    );
    assert_eq!(
        rpc_err(
            &lane_sock,
            "route.exhaust",
            json!({ "route": "claude", "reason": "spoof", "retry_after_secs": 60 })
        )
        .await
        .code,
        ERR_FORBIDDEN
    );

    let waiter_sock = sock.clone();
    let waiter = tokio::spawn(async move {
        rpc_ok_typed::<SlotLeaseView>(
            &waiter_sock,
            "slot.acquire",
            json!({ "kind": "build", "holder_id": "waiter-7", "wait_timeout_ms": 5000 }),
        )
        .await
    });
    wait_for_slot_waiters(&daemon, 1).await;
    let freed_slot = founder_leases[0].slot_index;
    rpc_ok(
        &sock,
        "slot.release",
        json!({ "lease_id": founder_leases[0].lease_id }),
    )
    .await;
    let acquired_7 = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("7th waiter must wake on release")
        .unwrap();
    assert_eq!(acquired_7.slot_index, freed_slot);

    rpc_ok(
        &sock,
        "slot.release",
        json!({ "lease_id": acquired_7.lease_id }),
    )
    .await;
    for l in &founder_leases[1..] {
        rpc_ok(&sock, "slot.release", json!({ "lease_id": l.lease_id })).await;
    }
    rpc_ok(
        &lane_sock,
        "slot.release",
        json!({ "lease_id": lease_lane_a.lease_id, "capability": cap_a }),
    )
    .await;

    rpc_ok(
        &sock,
        "stop",
        json!({ "attempt_id": att_b, "action": "kill" }),
    )
    .await;
    let st_after_stop: SlotStatusView =
        rpc_ok_typed(&sock, "slot.status", json!({ "kind": "build" })).await;
    assert_eq!(st_after_stop.active_count, 0);
    let leases_after_stop = daemon.core().store.list_port_leases().await.unwrap();
    assert_eq!(leases_after_stop.len(), 1);
    assert_eq!(leases_after_stop[0].attempt_id, att_a);

    daemon.shutdown().await.unwrap();

    let mut cfg2 = cfg;
    cfg2.stop_running_lanes_on_shutdown = true;
    let daemon2 = ForemandBuilder::new(cfg2)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(clock)
        .with_pressure_probe(probe)
        .with_capability_secret(secret)
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    let leases_after_restart = daemon2.core().store.list_port_leases().await.unwrap();
    assert!(
        leases_after_restart
            .iter()
            .any(|l| l.attempt_id == att_a && l.port_base == port_a)
    );
    let launch_c = rpc_ok(
        daemon2.socket_path(),
        "launch",
        json!({ "repo": "acme/app", "issues": [3] }),
    )
    .await;
    let port_c = launch_c["launched"][0]["port_base"].as_u64().unwrap() as u16;
    assert_ne!(
        port_c, port_a,
        "recovered port_lease must keep slot reserved across daemon restart"
    );

    daemon2.shutdown().await.unwrap();
}

async fn wait_for_slot_waiters(daemon: &ForemandDaemon, expected: usize) {
    wait_until_async(Duration::from_secs(2), || async {
        (daemon.core().governor.waiting_slot_acquirers() == expected).then_some(())
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for waiting_slot_acquirers == {expected} (actual={})",
            daemon.core().governor.waiting_slot_acquirers()
        )
    });
}

#[tokio::test]
async fn slot_acquire_wait_aborts_on_revocation_disconnect_and_shutdown() {
    let dir = TempDir::new().unwrap();
    let mut cfg = test_daemon_config(dir.path(), None);
    cfg.lane_socket_path = Some(dir.path().join("run/foremand-lane.sock"));
    cfg.governor.max_builds = 1;

    let clock = AtomicClock::arc(START_TS);
    let probe = Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal));
    let daemon = ForemandBuilder::new(cfg)
        .with_broker(Arc::new(InMemoryBrokerClient::with_clock(
            Arc::clone(&clock) as Arc<dyn Clock>,
        )))
        .with_clock(clock)
        .with_pressure_probe(probe)
        .with_webhook_enabled(false)
        .with_tracker_write(MockTrackerClient::with_armed_pulls())
        .start()
        .await
        .unwrap();

    register_and_seed(&daemon, "acme/app", &[1]).await;
    let sock = daemon.socket_path().to_path_buf();
    let lane_sock = daemon.lane_socket_path().unwrap().to_path_buf();

    let cap_fifo = FifoRendezvous::open(dir.path().join("cap.fifo")).unwrap();
    let launched = rpc_ok(
        &sock,
        "launch",
        json!({
            "repo": "acme/app",
            "issues": [1],
            "command": "/bin/sh",
            "args": ["-c", format!(
                "printf '%s\\n' \"$FOREMAN_LANE_CAP\" > '{}' && exec sleep 60",
                cap_fifo.path().display()
            )]
        }),
    )
    .await;
    let cap_id: Uuid = launched["launched"][0]["capability_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let lane_cap = cap_fifo
        .read_line_async(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(!lane_cap.is_empty());

    let held: SlotLeaseView = rpc_ok_typed(
        &sock,
        "slot.acquire",
        json!({ "kind": "build", "holder_id": "founder-hold" }),
    )
    .await;

    let ls = lane_sock.clone();
    let cap_clone = lane_cap.clone();
    let rev_waiter = tokio::spawn(async move {
        rpc_err(
            &ls,
            "slot.acquire",
            json!({ "kind": "build", "wait_timeout_ms": 60_000, "capability": cap_clone }),
        )
        .await
    });
    wait_for_slot_waiters(&daemon, 1).await;
    daemon.core().unregister_capability(cap_id, None);
    let rev_err = tokio::time::timeout(Duration::from_secs(2), rev_waiter)
        .await
        .expect("revoked waiter must abort immediately")
        .unwrap();
    assert_eq!(rev_err.code, ERR_FORBIDDEN);
    wait_for_slot_waiters(&daemon, 0).await;

    let mut raw_stream = UnixStream::connect(&sock).await.unwrap();
    let req = RpcRequest::new(
        "slot.acquire",
        json!({ "kind": "build", "holder_id": "ghost-client", "wait_timeout_ms": 60_000 }),
    );
    write_json_frame(&mut raw_stream, &req, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    wait_for_slot_waiters(&daemon, 1).await;
    drop(raw_stream);
    wait_for_slot_waiters(&daemon, 0).await;

    rpc_ok(&sock, "slot.release", json!({ "lease_id": held.lease_id })).await;
    let st: SlotStatusView = rpc_ok_typed(&sock, "slot.status", json!({ "kind": "build" })).await;
    assert_eq!(st.active_count, 0);

    let _held2: SlotLeaseView = rpc_ok_typed(
        &sock,
        "slot.acquire",
        json!({ "kind": "build", "holder_id": "founder-hold-2" }),
    )
    .await;
    let shut_sock = sock.clone();
    let shut_waiter = tokio::spawn(async move {
        rpc_err(
            &shut_sock,
            "slot.acquire",
            json!({ "kind": "build", "holder_id": "waiter-shutdown", "wait_timeout_ms": 60_000 }),
        )
        .await
    });
    wait_for_slot_waiters(&daemon, 1).await;
    tokio::time::timeout(Duration::from_secs(3), daemon.shutdown())
        .await
        .expect("daemon shutdown must not stall on waiting slot.acquire")
        .unwrap();
    let shut_err = tokio::time::timeout(Duration::from_secs(2), shut_waiter)
        .await
        .expect("waiter must receive ERR_SHUTTING_DOWN")
        .unwrap();
    assert_eq!(shut_err.code, ERR_SHUTTING_DOWN);
}
