use foreman_protocol::observability::AssessmentStatus;
use serde_json::{Value, json};

use super::*;
use crate::model::{ReviewState, SidecarRow, SidecarStatus};

fn id() -> AgentId {
    AgentId::coordinator(REPO).unwrap()
}

fn health(change: &Value) -> CoordinatorHealth {
    let mut health = json!({"loop_heartbeat_at": 1_000, "daemon_sync_age": 22, "draining": false,
        "emergency_stopped": false, "wakes_today": 0, "open_judges": 0, "open_lanes": 1,
        "undelivered_alerts": 0, "uncertain_alerts": 0});
    let change = change.as_object().unwrap().clone();
    health.as_object_mut().unwrap().extend(change);
    serde_json::from_value(health).unwrap()
}

impl Rig {
    fn with_coordinator() -> Self {
        let mut rig = Self::new(Ledger::default());
        rig.observer.config.coordinator = Some((id(), MINUTE));
        rig.restart();
        rig
    }

    /// What the coordinator pane prints for a report with these changes.
    fn report(&mut self, change: &Value) -> Vec<(DisplayKind, String)> {
        printed(&self.send(Input::Health(Some(health(change)))))
    }

    fn greeting(&self) -> Vec<String> {
        let lines = self.observer.greeting(&id(), self.now);
        lines.into_iter().map(|line| line.text).collect()
    }
}

fn printed(effects: &[Effect]) -> Vec<(DisplayKind, String)> {
    let lines = effects.iter().filter_map(|effect| match effect {
        Effect::Show(to, line) if *to == id() => Some((line.kind, line.text.clone())),
        _ => None,
    });
    lines.collect()
}

#[test]
fn the_first_report_prints_the_status_and_later_ones_only_changes() {
    use DisplayKind::{Error, Heading, Success, Warning};
    let mut rig = Rig::with_coordinator();
    assert!(rig.greeting().is_empty(), "nothing is known yet");
    let first = rig.report(&json!({}));
    let watching = "● WATCHING · sync 22s · wakes 0 · lanes 1 · judges 0 · alerts 0";
    let heading = "━━ Foreman Coordinator · acme/app ━━";
    assert_eq!(
        first,
        [
            (Heading, heading.to_owned()),
            (Success, watching.to_owned())
        ]
    );
    for change in [
        json!({}),
        json!({"daemon_sync_age": 40, "loop_heartbeat_at": 1_012}),
    ] {
        assert_eq!(rig.report(&change), [], "{change}");
    }
    let judge = json!({"role": "wake", "issue": 3576});
    for (change, kind, text) in [
        (
            json!({"active_judge": judge, "open_judges": 1, "wakes_today": 4, "daemon_sync_age": 5}),
            Heading,
            "⚡ JUDGE wake #3576 · sync 5s · wakes 4 · lanes 1 · judges 1 · alerts 0",
        ),
        (
            json!({"active_judge": judge, "undelivered_alerts": 1}),
            Warning,
            "▲ ALERTS UNDELIVERED · sync 22s · wakes 0 · lanes 1 · judges 0 · alerts 1 · judge wake #3576",
        ),
        (
            json!({"active_judge": {"role": "wake", "issue": 9}, "undelivered_alerts": 1}),
            Warning,
            "▲ ALERTS UNDELIVERED · sync 22s · wakes 0 · lanes 1 · judges 0 · alerts 1 · judge wake #9",
        ),
        (
            json!({"uncertain_alerts": 2}),
            Success,
            "● WATCHING · sync 22s · wakes 0 · lanes 1 · judges 0 · alerts 0 (2 uncertain)",
        ),
        (
            json!({"draining": true}),
            Warning,
            "◌ DRAINING · sync 22s · wakes 0 · lanes 1 · judges 0 · alerts 0",
        ),
        (
            json!({"draining": true, "emergency_stopped": true, "open_lanes": 2}),
            Error,
            "■ EMERGENCY STOP · sync 22s · wakes 0 · lanes 2 · judges 0 · alerts 0 · draining",
        ),
        (
            json!({"active_judge": {"role": "\u{1b}]52;c;x", "issue": 9}}),
            Success,
            watching,
        ),
    ] {
        let expected = format!("00:16:40Z {text}");
        assert_eq!(rig.report(&change), [(kind, expected)], "{change}");
        assert_eq!(rig.report(&change), [], "{change}");
    }
}

#[test]
fn a_heartbeat_that_stops_is_printed_once_even_if_reads_fail() {
    let mut rig = Rig::with_coordinator();
    rig.report(&json!({}));
    rig.now += 1_921_000;
    let stale = printed(&rig.send(Input::Health(None)));
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].0, DisplayKind::Error);
    assert!(stale[0].1.contains("HEARTBEAT STALE"), "{stale:?}");
    rig.now += 12_000;
    assert_eq!(printed(&rig.send(Input::Health(None))), []);
}

#[test]
fn a_pane_that_connects_gets_the_current_status_with_the_fleet() {
    let mut rig = Rig::with_coordinator();
    rig.report(&json!({}));
    let mut lanes = running(&[1, 2]);
    lanes[1].repo = "acme/other".to_owned();
    rig.send(snapshot(10, lanes));
    rig.report(&json!({"draining": true}));
    let greeting = rig.greeting();
    assert_eq!(greeting.len(), 3, "{greeting:?}");
    assert!(greeting[1].starts_with("◌ DRAINING"), "{greeting:?}");
    assert_eq!(
        greeting[2],
        "  ● app#1 · fm-app-1-a1b2c3 · working · implementing (default)"
    );
    assert_eq!(rig.greeting(), greeting, "each reconnect gets it");
    let lane = AgentId::lane(attempt(1));
    assert_eq!(rig.observer.greeting(&lane, rig.now), []);
}

#[test]
fn live_events_reach_the_coordinator_and_missed_ones_do_not() {
    use DisplayKind::{Error, Meta, Plain, Success, Warning};
    let mut rig = Rig::with_coordinator();
    rig.report(&json!({}));
    rig.send(snapshot(10, running(&[1])));
    rig.send(Input::EventsEnded(rig.stream));
    rig.send(snapshot(11, running(&[1])));
    assert_eq!(printed(&rig.event(11, started(2))), [], "it was missed");
    let handed_back = ObserverEvent::LaneExited {
        attempt: attempt(1),
        outcome: Some("hand_back".to_owned()),
        cause: Some("founder_step".to_owned()),
        pr: Some(9),
    };
    let unsafe_exit = ObserverEvent::LaneExited {
        attempt: attempt(5),
        outcome: Some("\u{1b}[2J".to_owned()),
        cause: None,
        pr: None,
    };
    let parked = ObserverEvent::LaneParked {
        attempt: attempt(3),
        pr: Some(9),
    };
    let opened = ObserverEvent::PrOpened {
        pr: 9,
        issues: vec![3],
        head: None,
        armed: false,
    };
    for (seq, (event, kind, text)) in (12..).zip([
        (started(3), Plain, "▶ lane #3 started (a1b2c3)"),
        (stalled(3, 1), Warning, "▲ lane #3 stalled (20m)"),
        (resumed(3), Plain, "▶ lane #3 resumed (conflict)"),
        (opened, Plain, "● PR #9 opened #3"),
        (parked, Success, "✓ lane #3 parked, PR #9 armed"),
        (
            handed_back,
            Warning,
            "✓ lane #1 exited: hand_back (founder_step) PR #9",
        ),
        (unsafe_exit, Error, "✗ lane a1b2c3 exited: failed"),
        (
            ObserverEvent::ApprovalArmed { pr: 9, issue: None },
            Success,
            "✓ PR #9 armed",
        ),
        (
            ObserverEvent::GateHeld { pr: 9, head: None },
            Warning,
            "▲ PR #9 gate held",
        ),
        (ObserverEvent::PrMerged { pr: 9 }, Success, "✓ PR #9 merged"),
        (ObserverEvent::PrClosed { pr: 8 }, Meta, "■ PR #8 closed"),
    ]) {
        assert_eq!(printed(&rig.event(seq, event)), [(kind, text.to_owned())]);
    }
    let foreign = SequencedEvent {
        seq: 90,
        repo: "acme/other".to_owned(),
        event: started(4),
    };
    assert_eq!(printed(&rig.send(Input::Event(rig.stream, foreign))), []);
}

#[test]
fn each_outcome_of_a_job_reaches_the_coordinator_once() {
    use DisplayKind::{Plain, Success, Warning};
    let mut rig = Rig::with_coordinator();
    rig.observer.config.sidecar_ms = Some(MINUTE);
    rig.report(&json!({}));
    let review = |state, phase: Option<&str>, verdict: Option<&str>| SidecarStatus::Review {
        is_discussion: false,
        round: 1,
        state,
        phase: phase.map(str::to_owned),
        verdict: verdict.map(str::to_owned),
    };
    let qa = |status| SidecarStatus::Qa {
        status,
        passed: 1,
        failed: 2,
        total: 3,
    };
    for (status, expected) in [
        (
            review(ReviewState::Queued, None, None),
            Some((Plain, "● review PR #9 r1 queued")),
        ),
        (
            review(ReviewState::Running, None, None),
            Some((Plain, "● review PR #9 r1 running")),
        ),
        (review(ReviewState::Running, Some("backend"), None), None),
        (
            review(ReviewState::Completed, None, Some("approve")),
            Some((Success, "✓ review PR #9 r1 approve")),
        ),
        (review(ReviewState::Completed, None, Some("approve")), None),
        (
            qa(AssessmentStatus::Running),
            Some((Plain, "● QA PR #9 running")),
        ),
        (
            qa(AssessmentStatus::Partial),
            Some((Warning, "▲ QA PR #9 partial (1/3)")),
        ),
    ] {
        let row = SidecarRow {
            id: attempt(1),
            repo: REPO.to_owned(),
            pr: Some(9),
            origin_issue: None,
            corr_issue: None,
            harness: None,
            model: None,
            error: None,
            status,
        };
        let snapshot = SidecarSnapshot {
            rows: vec![row],
            failures: vec![],
        };
        let shown = printed(&rig.send(Input::Sidecars(Some(snapshot))));
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(k, t)| (k, t.to_owned()))
            .collect();
        assert_eq!(shown, expected);
    }
}
