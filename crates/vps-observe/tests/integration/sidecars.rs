use std::fs;
use std::io::Read as _;

use serde_json::{Value, json};
use vps_observe::ObserveError;

use crate::support::{ATTEMPT, FULL_POLICY, Host, qa_log, review_log, shell_quote};

const REPO: &str = "vulcancodehq/prospector";
const SIDECARS: &str = r#"{"verb":"foreman-sidecars"}"#;

/// Prints lines on stdout and prose on stderr.
fn print(lines: &[Value], code: i32) -> String {
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    // Avoid /bin/sh heredocs: macOS /bin/sh writes heredoc temp files in /tmp, which Seatbelt denies.
    format!(
        "echo SECRET >&2\nprintf '%s' {}\nexit {code}",
        shell_quote(&lines)
    )
}

fn with(mut value: Value, changes: &Value) -> Value {
    let changes = changes.as_object().unwrap().clone();
    value.as_object_mut().unwrap().extend(changes);
    value
}

fn review() -> Value {
    json!({"schema_version": 1, "kind": "review_job", "repo": REPO, "pr": 9, "head_sha": "SECRET",
        "origin_issue": 3, "corr_issue": 4, "harness": "claude",
        "job_id": ATTEMPT, "reviewer_id": "SECRET", "job_kind": "review", "scope": "full",
        "round": 2, "state": "running", "verdict": null, "model": "opus", "effort": "SECRET",
        "started_at_ms": 5, "ended_at_ms": null, "error_code": null, "capture_status": "active"})
}

fn assessment() -> Value {
    json!({"schema_version": 1, "kind": "qa_assessment", "repo": REPO, "pr": null,
        "origin_issue": 3, "corr_issue": 4, "harness": "codex",
        "assessment_id": ATTEMPT, "target_kind": "SECRET", "status": "partial",
        "screens_total": 3, "screens_passed": 1, "screens_failed": 2, "model": null,
        "started_at_ms": 5, "ended_at_ms": 8, "error_code": "timeout",
        "capture_status": "complete"})
}

#[test]
fn sidecars_show_known_fields_of_the_pinned_repository() {
    let host = Host::new();
    let rows = [
        review(),
        json!({"kind": "lane_generation", "repo": REPO, "pr": 9}),
        with(review(), &json!({"repo": "acme/app"})),
        with(review(), &json!({"job_id": "SECRET"})),
        with(review(), &json!({"state": "SECRET prose"})),
        with(
            review(),
            &json!({"error_code": "SECRET prose", "model": "SECRET prose",
                "harness": "SECRET prose", "origin_issue": "SECRET", "corr_issue": null}),
        ),
        assessment(),
        with(assessment(), &json!({"repo": null})),
        json!("SECRET"),
    ];
    let body = format!("echo '{{'\n{}", print(&rows, 0));
    host.tool("systemd-run", &body);
    let shown = json!({"job_id": ATTEMPT, "repo": REPO, "pr": 9, "kind": "review", "round": 2,
        "origin_issue": 3, "corr_issue": 4, "harness": "claude",
        "state": "running", "verdict": null, "model": "opus", "error_code": null,
        "capture_status": "active", "started_at_ms": 5, "ended_at_ms": null});
    assert_eq!(
        host.answer(SIDECARS),
        json!({"repo": REPO,
            "reviews": [shown, with(shown.clone(), &json!({"model": null, "harness": null,
                "origin_issue": null, "corr_issue": null}))],
            "assessments": [{"assessment_id": ATTEMPT, "repo": REPO, "pr": null,
                "corr_issue": 4, "harness": "codex",
                "status": "partial", "screens_total": 3, "screens_passed": 1,
                "screens_failed": 2, "model": null, "error_code": "timeout",
                "capture_status": "complete", "started_at_ms": 5, "ended_at_ms": 8}]})
    );
    let started = &host.calls()[0];
    assert!(started.contains(" -p RuntimeMaxSec=30 "), "{started}");
    assert!(started.contains(" --uid=foreman-founder --gid=foreman-founder "));
    let command = "foreman telemetry export --repo vulcancodehq/prospector --last 50";
    assert!(started.ends_with(command), "{started}");
}

/// What `foreman logs` prints for the wanted review job.
fn log(status: &str, records: &Value) -> Value {
    json!({"job": {"job_id": ATTEMPT, "repo": REPO, "error": "SECRET"}, "records": records,
        "status": status, "capture_status": "active", "error": "SECRET"})
}

#[test]
fn a_sidecar_transcript_is_projected_and_scrubbed() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let text =
        |stream: &str, text: &str| json!({"stream": stream, "text": text, "phase": "SECRET"});
    let records = json!([
        text("stdout", "\u{1b}]52;c;QQ==\u{7}\u{202e}\u{9b}\u{7f} ghp_abcdefghijklmnopqrstuvwxyz"),
        text("stdout", concat!("-----BE", "GIN PRIVATE KEY-----")),
        text("stderr", &"é".repeat(5000)),
        text("stdout", "MIIhidden"),
        text("stdout", "-----END PRIVATE KEY-----"),
        text("other", "SECRET"),
        {"stream": "meta", "event": "transcript_end", "reason": "SECRET"},
        {"stream": "meta", "event": "SECRET prose"},
        "SECRET",
    ]);
    let suppressed = json!({"stream": "meta", "text": null, "event": "record_suppressed"});
    let shown = json!({"status": "eof", "capture_status": "active", "records": [
        {"stream": "stdout", "text": "␛]52;c;QQ==␇\u{fffd}\u{fffd}␡ [REDACTED]", "event": null},
        {"stream": "stdout", "text": "[REDACTED_PEM_BLOCK]", "event": null},
        {"stream": "stderr", "text": "é".repeat(2048), "event": null},
        {"stream": "stdout", "text": null, "event": "text_withheld"},
        {"stream": "stdout", "text": null, "event": "text_withheld"},
        suppressed,
        {"stream": "meta", "text": null, "event": "transcript_end"},
        suppressed,
        suppressed,
    ]});
    let review = log("eof", &records);
    let mut qa = review.clone();
    qa.as_object_mut().unwrap().remove("job");
    qa["assessment"] = json!({"assessment_id": ATTEMPT, "repo": REPO});
    for (request, printed, service) in [(review_log(), review, "review"), (qa_log(), qa, "qa")] {
        host.tool("systemd-run", &print(&[printed], 0));
        assert_eq!(host.answer(&request), shown, "{service}");
        let command =
            format!("foreman logs {service} {ATTEMPT} --repo vulcancodehq/prospector --json");
        let calls = host.calls();
        let started = &calls[calls.len() - 2];
        assert!(started.contains(" -p RuntimeMaxSec=30 "), "{started}");
        assert!(started.ends_with(&command), "{started}");
    }
}

#[test]
fn a_transcript_without_records_is_told_from_a_failure() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let empty = |status: &str, capture: Value| {
        Ok(json!({"status": status, "capture_status": capture, "records": []}))
    };
    let none = json!([]);
    let owned = |owner: Value| with(log("eof", &none), &json!({"job": owner}));
    let foreign = owned(json!({"job_id": ATTEMPT, "repo": "acme/app"}));
    let other = owned(json!({"job_id": "3f2504e0-4f89-41d3-9a0c-0305e82c3302", "repo": REPO}));
    let unlisted = |status: &str| {
        let mut answer = log(status, &none);
        answer.as_object_mut().unwrap().remove("records");
        answer
    };
    let invalid = Err(ObserveError::SourceInvalid);
    let failed = Err(ObserveError::SourceFailed);
    for (lines, code, expected) in [
        (vec![], 1, empty("unavailable", Value::Null)),
        (
            vec![log("pruned", &none)],
            1,
            empty("pruned", json!("active")),
        ),
        (
            vec![log("unavailable", &none)],
            1,
            empty("unavailable", json!("active")),
        ),
        (vec![log("eof", &none)], 1, empty("eof", json!("active"))),
        (vec![log("eof", &none)], 0, empty("eof", json!("active"))),
        (vec![log("SECRET", &none)], 0, invalid.clone()),
        (vec![log("eof", &json!({}))], 0, invalid.clone()),
        (vec![log("eof", &Value::Null)], 0, invalid.clone()),
        (vec![log("pruned", &json!("SECRET"))], 1, invalid.clone()),
        (vec![unlisted("eof")], 0, invalid.clone()),
        (vec![unlisted("unavailable")], 1, invalid.clone()),
        (vec![foreign], 0, invalid.clone()),
        (vec![other], 0, invalid.clone()),
        (vec![], 0, invalid),
        (vec![], 2, failed.clone()),
        (vec![log("failed", &none)], 2, failed),
    ] {
        host.tool("systemd-run", &print(&lines, code));
        let (result, output) = host.ask(&review_log());
        let answer = result.map(|()| serde_json::from_str(&output).unwrap());
        assert_eq!(answer, expected, "{code} {lines:?}");
        assert!(!output.contains("SECRET"));
    }
}

#[test]
fn a_grant_that_ends_during_the_read_withholds_the_answer() {
    let host = Host::new();
    host.policy(FULL_POLICY);
    let body = print(&[log("eof", &json!([]))], 0);
    host.tool(
        "systemd-run",
        &format!("rm \"$dir/etc/policy.json\"\n{body}"),
    );
    let (result, output) = host.ask(&review_log());
    assert_eq!(result, Err(ObserveError::PolicyRevoked));
    assert_eq!(output, "");
}

/// Many times the size of a pipe buffer.
const LARGE_RECORDS: usize = 600;

/// Both transcript verbs over a source with a transcript of more than 2 MB.
fn large_transcripts() -> [(Host, String); 2] {
    [
        ("job", "job_id", review_log()),
        ("assessment", "assessment_id", qa_log()),
    ]
    .map(|(owner, key, request)| {
        let host = Host::new();
        host.policy(FULL_POLICY);
        let record = json!({"stream": "stdout", "text": "é".repeat(2000)});
        let answer = json!({(owner): {(key): ATTEMPT, "repo": REPO}, "status": "eof",
                "capture_status": "complete", "records": vec![record; LARGE_RECORDS]});
        fs::write(host.root.join("answer.json"), answer.to_string()).unwrap();
        host.tool("systemd-run", "cat \"$dir/answer.json\"");
        (host, request)
    })
}

#[test]
fn a_large_transcript_arrives_whole_while_its_grant_lasts() {
    for (host, request) in large_transcripts() {
        let answer = host.answer(&request);
        let records = answer["records"].as_array().unwrap();
        assert_eq!(records.len(), LARGE_RECORDS);
        assert!(
            records
                .iter()
                .all(|record| record["text"].as_str().unwrap().len() == 4000)
        );
    }
}

#[test]
fn a_grant_that_ends_during_the_delivery_drops_the_unsent_rest() {
    let lanes_only = r#"{"version":1,"docker_logs":[],"unit_logs":[],"foreman_log_lane":true}"#;
    for ((host, request), next_policy) in large_transcripts().into_iter().zip(["{", lanes_only]) {
        let mut observer = host.start(request.as_bytes());
        let mut stdout = observer.stdout.take().unwrap();
        let mut output = vec![0];
        stdout.read_exact(&mut output).unwrap();
        host.policy(next_policy);
        let result_with_full_pipe = observer.thread.join().unwrap();
        assert_eq!(
            result_with_full_pipe,
            Err(ObserveError::PolicyRevoked),
            "{request}"
        );
        stdout.read_to_end(&mut output).unwrap();
        assert!(output.len() < 1_000_000, "{}", output.len());
        assert!(!output.ends_with(b"\n"), "the record stays incomplete");
    }
}
