use foreman_protocol::telemetry::ExportHarness;
use foreman_protocol::{DisplayKind, LaneState};
use serde_json::{Value, json};

use super::*;
use crate::model::{GenerationStart, LogEnding, LogLine, LogStream, ObserverEvent, WarningKind};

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
        target: None,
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
    for (sent, skill) in [
        (json!("pair:implement"), Some("pair:implement")),
        (json!("pair:design"), Some("pair:design")),
        (json!("my:own"), Some("custom")),
        (json!(" "), None),
        (json!(7), None),
        (json!(null), None),
    ] {
        let mut row = row(ID, json!(60));
        row["skill"] = sent.clone();
        let lanes = json!({"repo": REPO, "lanes": [row]}).to_string();
        let lanes = records::lanes(lanes.as_bytes(), REPO).unwrap();
        assert_eq!(lanes[0].skill.as_deref(), skill, "{sent}");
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
    assert!(record.lines[0].text.len() <= 4096 && record.lines[0].text.len() > 4090);
    assert!(record.lines[0].text.starts_with("\"␛é"));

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
        assert_eq!(
            (record.lines[0].text.as_str(), record.ending),
            (text, ending)
        );
        assert_eq!(record.lines[0].stream, LogStream::Meta);
    }

    let start = |event: &str, role: Value, harness: Value, model: Value| {
        let record = log(json!({"gen": 1, "seq": 1, "stream": "meta", "event": event,
            "role": role, "harness": harness, "model": model}));
        record.unwrap().generation_start
    };
    let known = |event| start(event, json!("designer"), json!("codex"), json!("@preset/x"));
    assert_eq!(
        known("generation_start"),
        Some(GenerationStart {
            designer: true,
            harness: Some(ExportHarness::Codex),
            model: Some("@preset/x".to_owned()),
        })
    );
    assert_eq!(known("generation_end"), None);
    let unknown = Some(GenerationStart {
        designer: false,
        harness: None,
        model: None,
    });
    for (role, harness, model) in [
        (json!(null), json!(null), json!(null)),
        (json!("judge"), json!("from_the_future"), json!("two words")),
        (json!(7), json!({}), json!([])),
    ] {
        assert_eq!(start("generation_start", role, harness, model), unknown);
    }
    let command = log(json!({"stream": "command", "text": "no log", "event": null})).unwrap();
    assert_eq!(
        (command.position, command.lines[0].text.as_str()),
        (None, "no log")
    );
    assert_eq!(log(json!({"stream": "stdout", "text": "x"})), None);
}

#[test]
fn missing_output_shows_only_a_known_reason_and_size() {
    for (event, fields, expected) in [
        ("record_suppressed", json!({}), "[record_suppressed]"),
        (
            "record_suppressed",
            json!({"reason": "oversized_record", "dropped_bytes": 1_100_000}),
            "[record_suppressed: oversized_record, 1075 KiB]",
        ),
        (
            "record_omitted",
            json!({"reason": "oversized_record", "omitted_bytes": 1}),
            "[record_omitted: oversized_record, 1 KiB]",
        ),
        (
            "text_withheld",
            json!({"reason": "unknown_after_loss", "dropped_bytes": 0}),
            "[text_withheld: unknown_after_loss]",
        ),
        (
            "stream_discontinuity",
            json!({"reason": "pipe_drop", "dropped_bytes": null}),
            "[stream_discontinuity: pipe_drop]",
        ),
        (
            "record_omitted",
            json!({"reason": "\u{1b}]52;c;x\u{7}", "omitted_bytes": 2048}),
            "[record_omitted: 2 KiB]",
        ),
        (
            "record_omitted",
            json!({"reason": "ghp_synthetic012345678901234567890123456", "omitted_bytes": 2048}),
            "[record_omitted: 2 KiB]",
        ),
        (
            "record_suppressed",
            json!({"reason": "from_the_future", "dropped_bytes": 2048}),
            "[record_suppressed: 2 KiB]",
        ),
        (
            "record_suppressed",
            json!({"reason": "undecodable_utf8"}),
            "[record_suppressed: undecodable_utf8]",
        ),
        (
            "fragment_discarded",
            json!({"reason": "unterminated_eof"}),
            "[fragment_discarded: unterminated_eof]",
        ),
        (
            "fragment_discarded",
            json!({"reason": "stream_loss"}),
            "[fragment_discarded: stream_loss]",
        ),
        (
            "text_withheld",
            json!({"reason": "pem_block"}),
            "[text_withheld: pem_block]",
        ),
        (
            "stream_discontinuity",
            json!({"reason": "recorder_drop"}),
            "[stream_discontinuity: recorder_drop]",
        ),
        (
            "transcript_end",
            json!({"capture_status": "ghp_synthetic012345678901234567890123456"}),
            "[transcript_end]",
        ),
        (
            "record_suppressed",
            json!({"reason": "zu groß", "dropped_bytes": -1}),
            "[record_suppressed]",
        ),
        (
            "record_suppressed",
            json!({"reason": 7, "dropped_bytes": "\u{1b}[2J"}),
            "[record_suppressed]",
        ),
    ] {
        let mut record = json!({"gen": 1, "seq": 1, "stream": "meta", "event": event});
        let fields = fields.as_object().unwrap().clone();
        record.as_object_mut().unwrap().extend(fields);
        let record = record.to_string();
        let lane = records::log(record.as_bytes()).unwrap().lines;
        let texts: Vec<_> = lane.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, [expected], "{record}");
        assert_eq!(records::sidecar_lines(record.as_bytes()), lane);
    }
}

#[test]
fn every_request_to_the_helper_names_a_configured_target_only() {
    let id = ID.parse().unwrap();
    let transcript = |kind| Query::Transcript {
        kind,
        id,
        cursor: None,
    };
    let repo = REPO.to_owned();
    for (query, expected) in [
        (Query::Status, json!({"verb": "foreman-status"})),
        (Query::Lanes(repo.clone()), json!({"verb": "foreman-lanes"})),
        (
            Query::Events { since: 7 },
            json!({"verb": "foreman-events", "since": 7}),
        ),
        (
            Query::Log { repo, attempt: id },
            json!({"verb": "foreman-log-lane", "attempt_id": ID}),
        ),
        (Query::Health, json!({"verb": "coord-health"})),
        (
            Query::Sidecars { repo: None },
            json!({"verb": "foreman-sidecars"}),
        ),
        (
            transcript(SidecarKind::Review),
            json!({"verb": "foreman-log-review", "job_id": ID}),
        ),
        (
            transcript(SidecarKind::Qa),
            json!({"verb": "foreman-log-qa", "assessment_id": ID}),
        ),
    ] {
        for target in [None, Some("foreman-e2e")] {
            let mut expected = expected.clone();
            if let Some(target) = target {
                expected["target"] = json!(target);
            }
            let source = VpsObserveSource {
                sudo: "/s".into(),
                helper: "/h".into(),
                target: target.map(str::to_owned),
            };
            let sent = source.invocation(&query).unwrap().stdin.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), expected);
        }
    }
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
        "state": "running", "verdict": null, "model": "@preset/x", "error_code": "two words",
        "origin_issue": 3, "corr_issue": 4, "harness": "claude"});
    let assessment = json!({"assessment_id": ID, "repo": REPO, "pr": null, "status": "partial",
        "screens_total": 3, "screens_passed": 1, "screens_failed": 2, "error_code": "timeout",
        "origin_issue": "3", "corr_issue": 4, "harness": "from_the_future"});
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
    let facts = snapshot.rows.iter();
    let facts = facts.map(|row| (row.origin_issue, row.corr_issue, row.harness));
    assert_eq!(
        facts.collect::<Vec<_>>(),
        [
            (Some(3), Some(4), Some(ExportHarness::Claude)),
            (None, Some(4), None)
        ]
    );
    assert_eq!(snapshot.rows[0].model.as_deref(), Some("@preset/x"));
    assert_eq!(records::sidecars(b"{}"), None);
}

#[test]
fn a_sidecar_record_without_agent_output_is_one_inert_line() {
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
        let [line] = &records::sidecar_lines(record.to_string().as_bytes())[..] else {
            panic!("not one line: {record}");
        };
        assert_eq!(
            (line.stream, line.text.as_str()),
            (stream, text),
            "{record}"
        );
    }
    let record = json!({"stream": "stdout", "text": long}).to_string();
    let lines = records::sidecar_lines(record.as_bytes());
    assert!(lines[0].text.len() <= 4096 && lines[0].text.len() > 4090);
}

#[test]
fn agent_records_are_formatted_before_they_are_cut_from_both_sources() {
    let prose = format!("First\u{240a}\u{1b}]52;c;x\u{240a}{}", "word ".repeat(2000));
    let agent = json!({"type": "assistant", "message": {"content": [
        {"type": "text", "text": prose},
        {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}},
    ]}});
    let telemetry = json!({"type": "turn.started"}).to_string();
    let display =
        json!([{"kind": "tool_error", "text": "a\u{1b}[2J"}, {"kind": "meta", "text": "b"}]);
    let styles = |lines: &[LogLine]| -> Vec<_> { lines.iter().map(LogLine::style).collect() };
    use DisplayKind::{Assistant, Meta, Plain, Stderr, ToolError, ToolUse};
    for (fields, expected) in [
        (
            json!({"text": agent.to_string()}),
            &[Assistant, Assistant, Assistant, ToolUse][..],
        ),
        (json!({"text": telemetry}), &[]),
        (json!({"text": null, "event": null}), &[]),
        (
            json!({"text": null, "event": null, "display": display}),
            &[ToolError, Meta],
        ),
        (json!({"text": r#"{"a":1}"#}), &[Plain]),
        (json!({"stream": "stderr", "text": telemetry}), &[Stderr]),
    ] {
        let mut record = json!({"gen": 1, "seq": 4, "stream": "stdout"});
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let lane = records::log(record.to_string().as_bytes()).unwrap();
        assert_eq!(
            (lane.position, styles(&lane.lines)),
            (Some((1, 4)), expected.to_vec())
        );
        assert_eq!(
            records::sidecar_lines(record.to_string().as_bytes()),
            lane.lines
        );
        let answer = json!({"status": "eof", "records": [record, record]});
        let transcript = records::transcript(answer.to_string().as_bytes()).unwrap();
        assert_eq!(transcript.records, [lane.lines.clone(), lane.lines.clone()]);
        let has_escape = |line: &LogLine| line.text.contains('\u{1b}');
        assert!(!lane.lines.iter().any(has_escape), "{record}");
    }
}

#[test]
fn display_lines_from_a_helper_share_the_limits_of_one_record() {
    let wide = "é".repeat(1500);
    let exact = "é".repeat(1024);
    for (sent, is_kept) in [
        (vec![wide.clone(), wide, "z".to_owned()], false),
        (vec![format!("a{}", "🦀".repeat(3000))], false),
        (vec!["\u{1b}".repeat(3000), "z".to_owned()], false),
        (vec!["é".to_owned(); 40], false),
        (vec![String::new(); 17], false),
        (vec![exact.clone(), exact.clone(), "z".to_owned()], false),
        (vec![exact.clone(), exact, String::new()], true),
        (vec!["a".to_owned(); 16], true),
    ] {
        let display = sent
            .iter()
            .map(|text| json!({"kind": "assistant", "text": text}));
        let record = json!({"gen": 1, "seq": 1, "stream": "stdout", "text": null, "event": null,
            "display": display.collect::<Vec<_>>()});
        let lane = records::log(record.to_string().as_bytes()).unwrap().lines;
        assert_eq!(records::sidecar_lines(record.to_string().as_bytes()), lane);
        let answer = json!({"status": "eof", "records": [record]}).to_string();
        let transcript = records::transcript(answer.as_bytes()).unwrap();
        assert_eq!(transcript.records, std::slice::from_ref(&lane));
        let texts: Vec<_> = lane.into_iter().map(|line| line.text).collect();
        assert!(!texts.is_empty() && texts.len() <= 16);
        assert!(texts.iter().map(String::len).sum::<usize>() <= 4096);
        assert!(!texts.concat().contains(['\u{1b}', 'z']));
        assert_eq!(texts == sent, is_kept);
    }
}

#[test]
fn a_malformed_record_keeps_its_place_in_a_whole_transcript() {
    let text = |text: &str| json!({"stream": "stdout", "text": text});
    let unknown = json!([{"kind": "from_the_future", "text": "x"}]);
    for malformed in [
        json!({"stream": "stdout", "text": 7}),
        json!({"stream": "stdout", "display": unknown}),
        json!(null),
    ] {
        let answer = json!({"status": "eof", "records": [text("a"), malformed, text("b")]});
        let transcript = records::transcript(answer.to_string().as_bytes()).unwrap();
        let shown = transcript.records.concat();
        let texts: Vec<_> = shown.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["a", "[record_suppressed]", "b"], "{malformed}");
    }
}
