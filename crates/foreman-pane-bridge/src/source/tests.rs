use foreman_protocol::LaneState;
use serde_json::{Value, json};

use super::*;
use crate::model::{LogEnding, LogStream, ObserverEvent, WarningKind};

const REPO: &str = "acme/app";
const ID: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";

fn local(event: &Value) -> ObserverEvent {
    let source = LocalForemanSource {
        foreman: "/f".into(),
        sidecars: SidecarSockets::default(),
    };
    let line = json!({"seq": 7, "repo": REPO, "event": event}).to_string();
    let event = source.event_parser()(line.as_bytes()).unwrap();
    assert_eq!((event.seq, event.repo.as_str()), (7, REPO));
    event.event
}

fn vps(fields: &Value) -> ObserverEvent {
    let source = VpsObserveSource {
        sudo: "/s".into(),
        helper: "/h".into(),
    };
    let mut row = json!({"seq": 7, "repo": REPO, "event_type": "x", "attempt_id": null,
        "issue": null, "attempt": null, "pr_number": null, "outcome": null, "cause": null,
        "route": null, "reason": null});
    let fields = fields.as_object().unwrap().clone();
    row.as_object_mut().unwrap().extend(fields);
    source.event_parser()(row.to_string().as_bytes())
        .unwrap()
        .event
}

#[test]
fn both_sources_give_the_same_events() {
    let attempt = ID.parse().unwrap();
    let rows = [
        (
            json!({"type": "lane_started", "repo": REPO, "issue": 3, "attempt_id": ID,
                "account": "primary", "ts_unix": 1}),
            json!({"event_type": "lane_started", "attempt_id": ID, "issue": 3}),
            ObserverEvent::LaneStarted { attempt, issue: 3 },
        ),
        (
            json!({"type": "lane_resumed", "repo": REPO, "issue": 3, "attempt_id": ID,
                "reason": "conflict", "ts_unix": 1}),
            json!({"event_type": "lane_resumed", "attempt_id": ID, "issue": 3,
                "reason": "conflict"}),
            ObserverEvent::LaneResumed {
                attempt,
                issue: 3,
                reason: Some("conflict".to_owned()),
            },
        ),
        (
            json!({"type": "lane_exited", "repo": REPO, "issue": 3, "attempt_id": ID,
                "exit": {"outcome": "exited", "code": 0}, "outcome": "hand_back", "pr": 9,
                "cause": "founder_step", "ts_unix": 1}),
            json!({"event_type": "lane_exited", "attempt_id": ID, "issue": 3, "pr_number": 9,
                "outcome": "hand_back", "cause": "founder_step"}),
            ObserverEvent::LaneExited {
                attempt,
                outcome: Some("hand_back".to_owned()),
                cause: Some("founder_step".to_owned()),
                pr: Some(9),
            },
        ),
        (
            json!({"type": "lane_parked_armed", "repo": REPO, "issue": 3, "attempt_id": ID,
                "pr_number": 9, "ts_unix": 1}),
            json!({"event_type": "lane_parked_armed", "attempt_id": ID, "pr_number": 9}),
            ObserverEvent::LaneParked {
                attempt,
                pr: Some(9),
            },
        ),
        (
            json!({"type": "pr_merged", "repo": REPO, "pr_number": 9, "ts_unix": 1}),
            json!({"event_type": "pr_merged", "pr_number": 9}),
            ObserverEvent::PrMerged { pr: 9 },
        ),
        (
            json!({"type": "event_of_a_newer_daemon"}),
            json!({"event_type": "lane_started", "attempt_id": "not a uuid"}),
            ObserverEvent::Other,
        ),
    ];
    for (from_local, from_vps, expected) in rows {
        assert_eq!(local(&from_local), expected);
        assert_eq!(vps(&from_vps), expected);
    }
}

#[test]
fn the_projection_leaves_out_minutes_and_heads() {
    let stalled = json!({"type": "lane_stalled", "repo": REPO, "issue": 3, "attempt": 2,
        "minutes": 20, "limit": 15, "ts_unix": 1});
    let warning = |minutes| ObserverEvent::LaneWarning {
        issue: 3,
        attempt_num: 2,
        kind: WarningKind::Stalled,
        minutes,
    };
    assert_eq!(local(&stalled), warning(Some(20)));
    let stalled = json!({"event_type": "lane_stalled", "issue": 3, "attempt": 2});
    assert_eq!(vps(&stalled), warning(None));

    let held = json!({"type": "acceptance_gate_held", "repo": REPO, "pr_number": 9,
        "head_sha": "aa", "conclusion": "x", "reasons": [], "ts_unix": 1});
    let head = Some("aa".to_owned());
    assert_eq!(local(&held), ObserverEvent::GateHeld { pr: 9, head });
    let held = json!({"event_type": "acceptance_gate_held", "pr_number": 9});
    assert_eq!(vps(&held), ObserverEvent::GateHeld { pr: 9, head: None });
}

#[test]
fn snapshots_take_both_time_forms_and_say_if_a_row_was_unreadable() {
    let row = |id: &str, at: Value| {
        json!({"attempt_id": id, "repo": REPO, "issue": 3, "attempt_num": 1,
            "state": "running", "route": "default", "account": "routed", "pr_number": 9,
            "started_at": at, "pid": 7})
    };
    let answer = |lanes: Value, notices: Value| {
        json!({"event_cursor": 4, "repos": [{"repo": REPO}], "lanes": lanes,
            "open_notices": notices})
        .to_string()
    };
    let printed = answer(json!([row(ID, json!("1970-01-01T00:01:00Z"))]), json!([{}]));
    let printed = records::status(printed.as_bytes()).unwrap();
    assert_eq!((printed.event_cursor, printed.open_notices), (4, 1));
    assert!(printed.complete);
    let unix = answer(json!([row(ID, json!(60)), row("x", json!(60))]), json!(2));
    let unix = records::status(unix.as_bytes()).unwrap();
    assert_eq!((unix.lanes.clone(), unix.open_notices), (printed.lanes, 2));
    assert!(!unix.complete);
    let lane = &unix.lanes[0];
    assert_eq!(
        (lane.started_at, lane.state),
        (Some(60), LaneState::Running)
    );

    for broken in [r#"{"lanes":[]}"#, r#"{"event_cursor":4}"#, "{\"event_cur"] {
        assert_eq!(records::status(broken.as_bytes()), None, "{broken}");
    }
    let lanes = json!({"repo": "acme/other", "lanes": []}).to_string();
    assert_eq!(records::lanes(lanes.as_bytes(), REPO), None);
}

#[test]
fn log_records_are_parsed_whole_and_then_cut() {
    let log = |record: Value| records::log(record.to_string().as_bytes());
    let long = "\"\u{1b}é".repeat(5_000);
    let record = log(json!({"v": 1, "gen": 2, "seq": 5, "stream": "stdout", "text": long}));
    let record = record.unwrap();
    assert_eq!(record.position, Some((2, 5)));
    assert!(record.line.text.len() <= 4096 && record.line.text.len() > 4090);
    assert!(record.line.text.starts_with("\"␛é"));

    for (event, status, text, ending) in [
        (
            "generation_end",
            Some("complete"),
            "[generation_end: complete]",
            Some(LogEnding::Generation),
        ),
        (
            "capture_interrupted",
            None,
            "[capture_interrupted]",
            Some(LogEnding::Generation),
        ),
        ("cap_reached", None, "[cap_reached]", Some(LogEnding::Cap)),
        ("text_withheld", None, "[text_withheld]", None),
    ] {
        let record = log(json!({"gen": 1, "seq": 1, "stream": "meta", "event": event,
            "capture_status": status}));
        let record = record.unwrap();
        assert_eq!((record.line.text.as_str(), record.ending), (text, ending));
        assert_eq!(record.line.stream, LogStream::Meta);
    }

    let start = log(
        json!({"gen": 1, "seq": 1, "stream": "meta", "event": "generation_start",
        "role": "designer", "model": "opus"}),
    );
    let start = start.unwrap();
    assert_eq!(
        (start.designer, start.model.as_deref()),
        (true, Some("opus"))
    );
    let command = log(json!({"stream": "command", "text": "no log", "event": null})).unwrap();
    assert_eq!(
        (command.position, command.line.text),
        (None, "no log".to_owned())
    );
    assert_eq!(log(json!({"stream": "stdout", "text": "x"})), None);
}

#[test]
fn only_a_policy_refusal_ends_the_retries() {
    for (code, stderr, end) in [
        (
            Some(2),
            "vps-observe: transcript_disabled: no\n",
            LogEnd::Refused,
        ),
        (
            Some(2),
            "x\nvps-observe: policy_revoked: no\n",
            LogEnd::Refused,
        ),
        (Some(2), "vps-observe: busy: slots\n", LogEnd::Ended),
        (Some(0), "vps-observe: policy_revoked: no\n", LogEnd::Ended),
        (Some(2), "policy_revoked: elsewhere\n", LogEnd::Ended),
        (None, "", LogEnd::Ended),
    ] {
        let stderr = stderr.to_owned();
        assert_eq!(vps::log_end(&Ended { code, stderr }), end);
    }
}

#[test]
fn both_sources_give_the_same_jobs() {
    let review = json!({"job_id": ID, "repo": REPO, "pr": 9, "kind": "discuss", "round": 2,
        "state": "running", "verdict": null, "model": "opus", "error_code": "two words"});
    let assessment = json!({"assessment_id": ID, "repo": REPO, "pr": null, "status": "partial",
        "screens_total": 3, "screens_passed": 1, "screens_failed": 2, "error_code": "timeout"});
    let mut refused = [review.clone(), review.clone(), review.clone()];
    refused[0]["job_id"] = json!("3F2504E0-4F89-41D3-9A0C-0305E82C3301");
    refused[1]["state"] = json!("from_the_future");
    refused[2]["repo"] = json!("../x");
    let mut reviews = vec![review.clone()];
    reviews.extend(refused);
    let answer = json!({"repo": REPO, "reviews": reviews, "assessments": [assessment.clone()]});
    let snapshot = records::sidecars(answer.to_string().as_bytes()).unwrap();
    let direct = [records::review(&review), records::assessment(&assessment)];
    assert_eq!(snapshot.rows, direct.map(Option::unwrap));
    assert_eq!(snapshot.rows[0].error, None);
    assert_eq!(snapshot.rows[1].error.as_deref(), Some("timeout"));
    assert_eq!(records::sidecars(b"{}"), None);
}

#[test]
fn every_sidecar_record_is_one_inert_line() {
    let long = "\"\u{1b}é".repeat(5_000);
    for (record, stream, text) in [
        (
            json!({"stream": "stderr", "text": "\u{1b}]52;c\n"}),
            LogStream::Stderr,
            "␛]52;c␊",
        ),
        (
            json!({"stream": "meta", "event": "transcript_end", "capture_status": "complete"}),
            LogStream::Meta,
            "[transcript_end: complete]",
        ),
        (
            json!({"stream": "stdout", "event": "text_withheld"}),
            LogStream::Meta,
            "[text_withheld]",
        ),
        (
            json!({"stream": "meta"}),
            LogStream::Meta,
            "[record_suppressed]",
        ),
        (json!("text"), LogStream::Meta, "[record_suppressed]"),
    ] {
        let line = records::sidecar_line(record.to_string().as_bytes());
        assert_eq!(
            (line.stream, line.text.as_str()),
            (stream, text),
            "{record}"
        );
    }
    let record = json!({"stream": "stdout", "text": long}).to_string();
    let line = records::sidecar_line(record.as_bytes());
    assert!(line.text.len() <= 4096 && line.text.len() > 4090);
}
