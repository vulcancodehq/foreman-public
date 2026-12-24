use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use foreman_protocol::observability::ERR_PAGE_TOO_SMALL;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, RpcError};
use serde_json::{Value, json};

use crate::history_support::{
    ASSESSMENT, Host, JOB, assessment, generation, job, no_transcript, page, screen, text_record,
    transcript, unknown_op,
};

const OLDER_JOB: &str = "6fa459ea-ee8a-4ca4-894e-db77e1603550";

fn matches(row: &Value, params: &Value, filters: &[&str]) -> bool {
    filters
        .iter()
        .all(|name| params[*name].is_null() || params[*name] == row[*name])
}

fn review_host(lines: Vec<String>) -> Host {
    let rows = [
        job(json!({"round": 2, "order_ts_ms": 3_000})),
        job(json!({"job_id": OLDER_JOB, "reviewer_id": "deep", "order_ts_ms": 2_000})),
        job(json!({"repo": "acme/web", "pr": 5, "order_ts_ms": 1_000})),
        job(json!({"pr": 5, "order_ts_ms": 500})),
    ];
    Host::new().reviewer(move |op, params| match op {
        "reviewer.list_jobs" => {
            let filters = ["job_id", "repo", "pr", "round", "reviewer_id"];
            let found = rows.iter().filter(|row| matches(row, params, &filters));
            let found: Vec<_> = found.cloned().collect();
            Ok(page("jobs", &found, params, 1))
        }
        "reviewer.transcript" => {
            let own = [text_record(json!({}), params["job_id"].as_str().unwrap())];
            let shown = [&own[..], &lines].concat();
            Ok(transcript(&shown, params, 2))
        }
        _ => unknown_op(op),
    })
}

#[test]
fn a_review_transcript_is_selected_without_ambiguity() {
    let host = review_host(Vec::new());
    for (args, code, stdout, stderr) in [
        (vec![JOB], EXIT_OK, JOB, ""),
        (vec!["pr:9", "--repo", "Acme/App"], EXIT_OK, JOB, ""),
        (vec!["pr:9"], EXIT_OK, JOB, ""),
        (vec!["pr:9", "--round", "1"], EXIT_OK, OLDER_JOB, ""),
        (vec!["pr:9", "--reviewer", "deep"], EXIT_OK, OLDER_JOB, ""),
        (vec!["pr:9", "--round", "7"], EXIT_FINDINGS, "", ""),
        (vec![JOB, "--repo", "acme/none"], EXIT_FINDINGS, "", ""),
        (vec!["pr:5"], EXIT_USAGE_OR_ERROR, "", "acme/app, acme/web"),
        (vec!["9"], EXIT_USAGE_OR_ERROR, "", "pr:9"),
        (vec!["../../etc/passwd"], EXIT_USAGE_OR_ERROR, "", "UUID"),
        (
            vec!["pr:9", "--repo", "a/b/c"],
            EXIT_USAGE_OR_ERROR,
            "",
            "--repo",
        ),
        (
            vec!["pr:9", "--tail", "0"],
            EXIT_USAGE_OR_ERROR,
            "",
            "--tail",
        ),
    ] {
        let (status, out, err) = host.run(&[&["logs", "review"][..], &args].concat());
        assert_eq!(status, Some(code), "{args:?}: {err}");
        let last = out.lines().last().unwrap_or_default();
        assert!(last.ends_with(stdout), "{args:?}: {out}");
        assert!(err.contains(stderr), "{args:?}: {err}");
    }
}

#[test]
fn a_tail_holds_the_last_records_even_if_a_page_holds_fewer() {
    let lines: Vec<_> = (0..9)
        .map(|n| text_record(json!({}), &format!("record {n}")))
        .collect();
    let host = review_host(lines);
    for (tail, count) in [(None, 10), (Some("2"), 2), (Some("5"), 5), (Some("50"), 10)] {
        let mut args = vec!["--json", "logs", "review", JOB];
        args.extend(tail.iter().flat_map(|count| ["--tail", count]));
        let (status, out, err) = host.run(&args);
        assert_eq!(status, Some(EXIT_OK), "{tail:?}: {err}");
        let document: Value = serde_json::from_str(&out).unwrap();
        let records = document["records"].as_array().unwrap();
        assert_eq!(records.len(), count, "{tail:?}");
        assert_eq!(records[count - 1]["text"], "record 8", "{tail:?}");
        assert_eq!(document["job"]["job_id"], JOB);
        assert_eq!(
            (&document["status"], &document["error"]),
            (&json!("eof"), &Value::Null)
        );
    }
}

fn qa_host(lines: Vec<String>) -> Host {
    Host::new().qa(move |op, params| match op {
        "qa.list_assessments" => {
            let known = ["home", "cart"].map(Value::from);
            let wanted = &params["scenario_id"];
            let rows = if wanted.is_null() || known.contains(wanted) {
                vec![assessment(json!({}))]
            } else {
                Vec::new()
            };
            Ok(page("assessments", &rows, params, 5))
        }
        "qa.assessment_detail" => Ok(json!({
            "assessment": assessment(json!({})),
            "screens": [screen(0, "home"), screen(1, "cart")],
        })),
        "qa.transcript" => Ok(transcript(&lines, params, 2)),
        _ => unknown_op(op),
    })
}

#[test]
fn a_scenario_limits_the_assessment_its_screens_and_its_records() {
    let record = |scenario: &str, text: &str| text_record(json!({"scenario_id": scenario}), text);
    let host = qa_host(vec![
        record("cart", "c1"),
        record("home", "h1"),
        record("cart", "c2"),
        record("home", "h2"),
        record("home", "h3"),
    ]);
    for (args, screens, texts) in [
        (vec!["pr:9"], 2, vec!["c1", "h1", "c2", "h2", "h3"]),
        (vec![ASSESSMENT, "--scenario", "cart"], 1, vec!["c1", "c2"]),
        (
            vec!["pr:9", "--scenario", "home", "--tail", "2"],
            1,
            vec!["h2", "h3"],
        ),
        (
            vec!["pr:9", "--scenario", "cart", "--tail", "1"],
            1,
            vec!["c2"],
        ),
    ] {
        let (status, out, err) = host.run(&[&["--json", "logs", "qa"][..], &args].concat());
        assert_eq!(status, Some(EXIT_OK), "{args:?}: {err}");
        let document: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(document["screens"].as_array().unwrap().len(), screens);
        assert_eq!(document["assessment"]["assessment_id"], ASSESSMENT);
        let shown: Vec<_> = document["records"].as_array().unwrap().iter().collect();
        let shown: Vec<_> = shown
            .iter()
            .map(|row| row["text"].as_str().unwrap())
            .collect();
        assert_eq!(shown, texts, "{args:?}");
    }
    let (status, out, _) = host.run(&["logs", "qa", "pr:9", "--scenario", "none"]);
    assert_eq!((status, out.as_str()), (Some(EXIT_FINDINGS), ""));
    let (status, _, err) = host.run(&["logs", "qa", "9"]);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR));
    assert!(err.contains("issue:9"), "{err}");
}

#[test]
fn a_transcript_that_cannot_be_read_is_reported_with_the_facts_of_its_owner() {
    type Read = fn(usize) -> Result<Value, RpcError>;
    let cases: [(&str, Read, i32, &str); 7] = [
        (
            "pruned",
            |_| Ok(no_transcript("pruned", "pruned")),
            EXIT_FINDINGS,
            "pruned",
        ),
        (
            "unavailable",
            |_| Ok(no_transcript("unavailable", "unavailable")),
            EXIT_FINDINGS,
            "unavailable",
        ),
        (
            "empty",
            |_| Ok(no_transcript("eof", "partial")),
            EXIT_FINDINGS,
            "partial",
        ),
        (
            "always stale",
            |_| Ok(no_transcript("stale_cursor", "active")),
            EXIT_USAGE_OR_ERROR,
            "stale_cursor",
        ),
        (
            "too small",
            |_| Err(RpcError::new(ERR_PAGE_TOO_SMALL, "budget too small")),
            EXIT_USAGE_OR_ERROR,
            "foreman upgrade",
        ),
        (
            "hostile refusal",
            |_| Err(RpcError::new("oops", "\u{1b}[2J\u{202e}")),
            EXIT_USAGE_OR_ERROR,
            "\u{241b}[2J\u{fffd}",
        ),
        (
            "endless",
            |_| {
                Ok(json!({
                    "status": "ok", "capture_status": "active", "lines": [], "has_more": true,
                    "next_cursor": "1",
                }))
            },
            EXIT_USAGE_OR_ERROR,
            "does not advance",
        ),
    ];
    for (name, read, code, reason) in cases {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let host = Host::new().reviewer(move |op, params| match op {
            "reviewer.list_jobs" => Ok(page("jobs", &[job(json!({}))], params, 5)),
            _ => read(counted.fetch_add(1, Ordering::SeqCst)),
        });
        for tail in [&[][..], &["--tail", "3"]] {
            calls.store(0, Ordering::SeqCst);
            let args = [&["--json", "logs", "review", JOB][..], tail].concat();
            let (status, out, err) = host.run(&args);
            assert_eq!(status, Some(code), "{name}: {err}");
            assert!(err.contains(reason), "{name}: {err}");
            let document: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(document["job"]["job_id"], JOB, "{name}");
            assert_eq!(document["records"], json!([]), "{name}");
            assert!(calls.load(Ordering::SeqCst) <= 4, "{name}");
        }
    }
}

#[test]
fn a_transcript_that_is_replaced_between_pages_ends_the_output_as_incomplete() {
    let host = Host::new().reviewer(|op, params| match op {
        "reviewer.list_jobs" => Ok(page("jobs", &[job(json!({}))], params, 5)),
        _ if params["cursor"].is_null() => Ok(json!({
            "status": "ok", "capture_status": "active", "lines": [text_record(json!({}), "one")],
            "has_more": true, "next_cursor": "1",
        })),
        _ => Ok(no_transcript("stale_cursor", "active")),
    });
    let (status, out, err) = host.run(&["--json", "logs", "review", JOB]);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{err}");
    let document: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(document["records"].as_array().unwrap().len(), 1);
    assert_eq!(document["status"], "stale_cursor");
}

#[test]
fn only_a_sidecar_with_the_expected_uid_is_believed() {
    let mut host = review_host(Vec::new());
    let uid = foreman_ipc::current_euid();
    for (value, code, reason) in [
        (uid.to_string(), EXIT_OK, ""),
        (
            (uid + 1).to_string(),
            EXIT_USAGE_OR_ERROR,
            "peer UID mismatch",
        ),
        (
            "nobody".to_owned(),
            EXIT_USAGE_OR_ERROR,
            "PAIR_REVIEWER_UID",
        ),
        (String::new(), EXIT_USAGE_OR_ERROR, "PAIR_REVIEWER_UID"),
    ] {
        host.set("PAIR_REVIEWER_UID", value.clone());
        let (status, out, err) = host.run(&["logs", "review", JOB]);
        assert_eq!(status, Some(code), "{value:?}: {err}");
        assert_eq!(out.is_empty(), code != EXIT_OK, "{value:?}: {out}");
        assert!(err.contains(reason), "{value:?}: {err}");
    }
    let (status, out, err) = Host::new().run(&["logs", "qa", ASSESSMENT]);
    assert_eq!((status, out.as_str()), (Some(EXIT_USAGE_OR_ERROR), ""));
    assert!(err.contains("no-qa.sock"), "{err}");
}

#[test]
fn text_from_a_sidecar_cannot_control_the_terminal() {
    let hostile = "\u{1b}]0;title\u{7}\u{202e}\u{9b}2J";
    let mut lines = vec![text_record(json!({"subtask": hostile}), hostile)];
    lines.push(json!({"stream": hostile, "event": hostile, (hostile): hostile}).to_string());
    lines.push(format!("not json {hostile}"));
    let host = Host::new().reviewer(move |op, params| match op {
        "reviewer.list_jobs" => {
            let row = job(json!({"model": hostile, "error_code": hostile, "state": hostile}));
            Ok(page("jobs", &[row], params, 5))
        }
        _ => Ok(transcript(&lines, params, 9)),
    });
    let dangerous = |c: char| c != '\n' && (c.is_control() || c == '\u{202e}');
    for json in [&[][..], &["--json"]] {
        let (status, out, _) = host.run(&[&["logs", "review", JOB][..], json].concat());
        assert_eq!(status, Some(EXIT_OK));
        assert!(!out.contains(dangerous), "{out:?}");
        assert!(!out.contains("\\u001b"), "{out:?}");
        assert!(out.contains("not json"), "{out:?}");
    }
}

#[test]
fn an_id_that_is_not_canonical_is_never_asked_for() {
    for id in [
        "../../etc/passwd",
        "6FA459EA-EE8A-4CA4-894E-DB77E160355E",
        "",
    ] {
        let host = Host::new().reviewer(move |op, params| match op {
            "reviewer.list_jobs" => Ok(page("jobs", &[job(json!({"job_id": id}))], params, 5)),
            _ => panic!("read the transcript of {params}"),
        });
        let args = ["logs", "review", "pr:9", "--repo", "acme/app"];
        let (status, out, err) = host.run(&args);
        assert_eq!(
            (status, out.as_str()),
            (Some(EXIT_USAGE_OR_ERROR), ""),
            "{id:?}"
        );
        assert!(err.contains("canonical UUID"), "{err}");
    }
    for id in [
        "550E8400-E29B-41D4-A716-446655440000",
        "550e8400e29b41d4a716446655440000",
        "{550e8400-e29b-41d4-a716-446655440000}",
    ] {
        let host = Host::new().foremand(move |op, params| match op {
            "observability.list_generations" => {
                let rows = [generation(json!({"attempt_id": id}))];
                Ok(page("generations", &rows, params, 5))
            }
            _ => unknown_op(op),
        });
        let args = ["logs", "lane", "pr:9", "--repo", "acme/app"];
        let (status, out, err) = host.run(&args);
        assert_eq!(
            (status, out.as_str()),
            (Some(EXIT_USAGE_OR_ERROR), ""),
            "{id}: {err}"
        );
        let asked = host.asked.lock().unwrap();
        assert_eq!(*asked, ["observability.list_generations"], "{id}");
    }
}

#[test]
fn a_reader_that_goes_away_ends_the_output_quietly() {
    let host = review_host(vec![text_record(json!({}), "unread")]);
    for args in [
        &["logs", "review", JOB][..],
        &["--json", "logs", "review", JOB],
        &["telemetry", "export"],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = host.command(args).stdout(writer).output().unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(EXIT_OK), "{args:?}: {err}");
        assert!(!err.contains("cannot write"), "{args:?}: {err}");
    }
}
