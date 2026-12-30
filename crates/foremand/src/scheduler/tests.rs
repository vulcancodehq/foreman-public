use foreman_protocol::{LaneAccount, LaneState, PressureLevel, RouteExhaustionReportParams};
use foreman_runtime::{HostPressureSnapshot, StaticPressureProbe};
use foreman_store::{RouteExhaustionRecord, Store};
use foreman_test_support::clocks::{AtomicClock, FixedClock};
use std::sync::Arc;
use tempfile::tempdir;

use super::{ResolvedRoute, ResourceGovernor};
use crate::config::{DaemonConfig, GovernorConfig};
use crate::core::{CoreServices, DaemonCore};
use crate::error::ForemandError;
use crate::{InMemoryBrokerClient, SidecarEndpoints};

#[tokio::test]
async fn resume_admission_honors_memory_pressure() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();
    let config = GovernorConfig::default();
    let now = 1_755_000_000;
    let cases = [
        (PressureLevel::Normal, LaneState::Exited, true),
        (PressureLevel::Normal, LaneState::ParkedArmed, true),
        (PressureLevel::Warn, LaneState::Exited, false),
        (PressureLevel::Warn, LaneState::ParkedArmed, true),
        (PressureLevel::Critical, LaneState::Exited, false),
        (PressureLevel::Critical, LaneState::ParkedArmed, false),
    ];
    for (pressure, state, admit) in cases {
        let governor = ResourceGovernor::new(
            config.clone(),
            store.clone(),
            FixedClock::arc(now),
            Arc::new(StaticPressureProbe::with_level(pressure)),
        );
        let decision = governor
            .check_resume_admission("acme/app", "attempt", state)
            .await;
        if admit {
            assert!(decision.is_ok(), "{pressure:?} {state:?}: {decision:?}");
        } else {
            assert!(
                matches!(decision, Err(ForemandError::ConcurrencyLimit { retry_at: Some(ts), .. })
                    if ts == now + config.pressure_poll_interval_secs as i64),
                "{pressure:?} {state:?}: {decision:?}"
            );
        }
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn launch_admission_uses_the_worse_of_cpu_and_memory_pressure() {
    use PressureLevel::{Critical, Normal, Warn};

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();
    let config = DaemonConfig::in_dir(dir.path());
    let clock = AtomicClock::arc(1_755_000_000);
    let twelve_cores = (Some(12), Some(12));
    let cases = [
        (Normal, Some(12.0), twelve_cores, Normal),
        (Normal, Some(18.0), twelve_cores, Normal),
        (Normal, Some(30.0), twelve_cores, Warn),
        (Normal, Some(35.0), twelve_cores, Warn),
        (Normal, Some(42.0), twelve_cores, Critical),
        (Warn, Some(42.0), twelve_cores, Critical),
        (Critical, Some(3.0), twelve_cores, Critical),
        (Warn, None, twelve_cores, Warn),
        (Normal, Some(42.0), (None, None), Normal),
        (Normal, Some(42.0), (Some(0), None), Normal),
    ];
    for (memory, cpu_load_1m, (cpu_cores, reported_cores), expected) in cases {
        let core = DaemonCore::with_services(
            config.clone(),
            store.clone(),
            CoreServices {
                broker: Arc::new(InMemoryBrokerClient::new()),
                clock: clock.clone(),
                sidecar_endpoints: SidecarEndpoints::in_dir(dir.path()),
                pressure_probe: Arc::new(StaticPressureProbe::new(HostPressureSnapshot {
                    cpu_load_1m,
                    cpu_cores,
                    ..HostPressureSnapshot::synthetic(memory)
                })),
            },
        )
        .unwrap();
        let governor = &core.governor;
        assert_eq!(governor.pressure_level(), memory);
        for _ in 1..config.governor.cpu_load_confirm_polls {
            clock.advance(5);
            governor.poll_pressure(&core).await.unwrap();
        }
        let pressure = governor.status_view().await.unwrap().pressure;
        assert_eq!(pressure.level, expected, "{cpu_load_1m:?}/{cpu_cores:?}");
        assert_eq!(
            (pressure.cpu_load_1m, pressure.cpu_cores),
            (cpu_load_1m, reported_cores)
        );
        assert_eq!(
            governor.should_suppress_background_sync(),
            expected == Critical
        );
        let decision = governor.check_launch_admission("acme/app", 1).await;
        if expected == Normal {
            assert!(decision.is_ok(), "{decision:?}");
        } else {
            assert!(matches!(
                decision,
                Err(ForemandError::ConcurrencyLimit { .. })
            ));
        }
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn route_failover_respects_workspace_account_and_reset_times() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();
    let now = 1_755_000_000;
    let governor = ResourceGovernor::new(
        GovernorConfig::default(),
        store.clone(),
        FixedClock::arc(now),
        Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal)),
    );
    for (route, retry_after_secs) in [("Claude", 40), ("agy", 10)] {
        governor
            .report_route_exhaustion(RouteExhaustionReportParams {
                route: route.to_owned(),
                reason: "capacity".to_owned(),
                retry_after_secs,
            })
            .await
            .unwrap();
    }

    use LaneAccount::{Primary, Routed};
    let cases = [
        (" CODEX ", Primary, None, "CODEX", Primary, false),
        ("default", Primary, None, "codex", Primary, true),
        ("claude", Primary, Some(Primary), "codex", Primary, true),
        ("default", Routed, None, "open-weights", Routed, false),
        ("claude", Routed, None, "open-weights", Routed, true),
        (
            "claude",
            Primary,
            Some(Routed),
            "open-weights",
            Routed,
            true,
        ),
    ];
    for (requested, account, required, route, selected_account, failed_over) in cases {
        let selected = governor
            .resolve_route(requested, account, required)
            .await
            .unwrap();
        assert_eq!(
            selected,
            ResolvedRoute {
                route: route.to_owned(),
                account: selected_account,
                failed_over,
            },
            "{requested:?} {account:?} {required:?}"
        );
    }

    governor
        .report_route_exhaustion(RouteExhaustionReportParams {
            route: "codex".to_owned(),
            reason: "capacity".to_owned(),
            retry_after_secs: 20,
        })
        .await
        .unwrap();
    assert_eq!(
        governor
            .resolve_route("claude", Primary, None)
            .await
            .unwrap(),
        ResolvedRoute {
            route: "open-weights".to_owned(),
            account: Routed,
            failed_over: true,
        }
    );

    for (mark, requested, selected) in [
        ("route:open-weights", "glm", Some("glm")),
        ("route:glm", "glm", Some("open-weights")),
        ("openrouter", "glm", None),
    ] {
        governor
            .report_route_exhaustion(RouteExhaustionReportParams {
                route: mark.to_owned(),
                reason: "capacity".to_owned(),
                retry_after_secs: 30,
            })
            .await
            .unwrap();
        let resolved = governor.resolve_route(requested, Routed, None).await;
        match selected {
            Some(route) => assert_eq!(resolved.unwrap().route, route, "{mark}"),
            None => assert!(
                matches!(resolved, Err(ForemandError::ConcurrencyLimit { retry_at: Some(ts), .. })
                    if ts == now + 30),
                "{mark}"
            ),
        }
    }

    let held = governor
        .resolve_route("claude", Primary, Some(Primary))
        .await;
    assert!(
        matches!(held, Err(ForemandError::ConcurrencyLimit { retry_at: Some(ts), .. })
            if ts == now + 10),
        "{held:?}"
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn marks_of_one_route_end_together_while_alternatives_end_separately() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();
    let now = 1_755_000_000;
    let governor = ResourceGovernor::new(
        GovernorConfig::default(),
        store.clone(),
        FixedClock::arc(now),
        Arc::new(StaticPressureProbe::with_level(PressureLevel::Normal)),
    );
    for (harness, route, reset_at) in [
        ("claude", "claude", Some(now + 10)),
        ("governor", "claude", None),
        ("claude", "codex", Some(now + 90)),
        ("governor", "Codex", Some(now + 20)),
        ("governor", "agy", Some(now + 50)),
        ("governor", "open-weights", Some(now + 70)),
    ] {
        store
            .upsert_route_exhaustion(RouteExhaustionRecord {
                role: "implementer".to_owned(),
                harness: harness.to_owned(),
                route: route.to_owned(),
                reason: "capacity".to_owned(),
                reset_at,
                marked_at: now,
            })
            .await
            .unwrap();
    }
    let marks = governor.active_exhausted_routes().await.unwrap();
    assert_eq!(marks["claude"], None);
    assert_eq!(marks["codex"], Some(now + 90));
    let refused = governor
        .resolve_route("default", LaneAccount::Primary, None)
        .await;
    assert!(
        matches!(refused, Err(ForemandError::ConcurrencyLimit { retry_at: Some(ts), .. })
            if ts == now + 50),
        "{refused:?}"
    );
    store.shutdown().await.unwrap();
}
