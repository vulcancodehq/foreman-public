use super::*;
use serde_json::json;

#[test]
fn older_event_rows_decode_with_default_evidence() {
    let rows = [
        json!({
            "type": "lane_exited", "repo": "org/repo", "issue": 4,
            "attempt_id": "11111111-2222-4333-8444-555555555555",
            "exit": { "outcome": "exited", "code": 0 }, "ts_unix": 100
        }),
        json!({
            "type": "pr_opened", "repo": "org/repo", "pr_number": 9,
            "head_sha": "abc123", "ts_unix": 100
        }),
        json!({
            "type": "pr_attention_changed", "repo": "org/repo", "pr_number": 9,
            "reason": "disarmed", "ts_unix": 100
        }),
        json!({
            "type": "health_changed", "repo": "org/repo",
            "status": {"state": "passed"}, "ts_unix": 100
        }),
        json!({
            "type": "release_changed", "repo": "org/repo", "tag": "v1.0.0",
            "state": "failed", "ts_unix": 100
        }),
    ];
    let legacy_exit = rows[0].clone();
    let [exited, opened, attention, health, release] =
        rows.map(|row| serde_json::from_value::<WatchEvent>(row).unwrap());
    assert!(matches!(
        exited,
        WatchEvent::LaneExited {
            outcome: None,
            pr: None,
            ref details,
            ..
        } if **details == LaneExitDetails::default()
    ));
    assert_eq!(serde_json::to_value(&exited).unwrap(), legacy_exit);
    assert!(
        matches!(opened, WatchEvent::PrOpened {ref issues, branch: None, armed: false, ..} if issues.is_empty())
    );
    assert!(
        matches!(attention, WatchEvent::PrAttentionChanged { evidence, .. } if *evidence == PrAttentionEvidence::default())
    );
    assert!(matches!(health, WatchEvent::HealthChanged {
        status: HealthStatus::Passed, kind: HealthFailureKind::Source, commit,
        pr: None, recovered: None, incident: None, ..
    } if commit.is_empty()));
    assert!(matches!(release, WatchEvent::ReleaseChanged {
        status: ReleaseLifecycleState::Failed, kind: HealthFailureKind::Release,
        commit, pr: None, recovered: None, incident: None, ..
    } if commit.is_empty()));
}

#[test]
fn health_status_failed_requires_structured_kind_and_detail() {
    let failed = HealthStatus::Failed {
        kind: HealthFailureKind::Release,
        detail: "release job failed".to_owned(),
    };
    let encoded = serde_json::to_value(&failed).unwrap();
    assert_eq!(
        encoded,
        json!({
            "state": "failed",
            "kind": "release",
            "detail": "release job failed"
        })
    );
    assert_eq!(
        serde_json::from_value::<HealthStatus>(encoded).unwrap(),
        failed
    );
    assert!(serde_json::from_value::<HealthStatus>(json!({ "state": "failed" })).is_err());
    assert!(serde_json::from_value::<HealthStatus>(json!({ "state": "unknown" })).is_err());

    for outcome in [
        LaneExitOutcome::Exited { code: 1 },
        LaneExitOutcome::Signaled { signal: 15 },
        LaneExitOutcome::Unknown,
    ] {
        let val = serde_json::to_value(outcome).unwrap();
        assert_eq!(
            serde_json::from_value::<LaneExitOutcome>(val).unwrap(),
            outcome
        );
    }
    assert!(serde_json::from_value::<LaneExitOutcome>(json!({ "outcome": "exited" })).is_err());
}

#[test]
fn default_scenarios_from_an_older_sidecar_decode_without_findings() {
    let row = json!({
        "type": "visual_default_result", "repo": "org/repo", "commit": "abc", "pr": 9,
        "status": "failed", "run_id": "run", "reason": null, "ts_unix": 100,
        "scenarios": [{"scenario": "header", "review_id": "r", "run": "head", "verdict": "failed"}],
    });
    let event: WatchEvent = serde_json::from_value(row.clone()).unwrap();
    assert!(
        matches!(&event, WatchEvent::VisualDefaultResult { scenarios, .. } if scenarios[0].findings.is_empty() && scenarios[0].findings_omitted == 0)
    );
    assert_eq!(serde_json::to_value(&event).unwrap(), row);
}
