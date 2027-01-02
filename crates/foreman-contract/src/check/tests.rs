use foreman_protocol::{CheckState, CheckVerdict, RepoSlug, canonical_json_digest};
use serde_json::{Value, json};

use super::*;

const APP: u64 = 1234;
const ANCHOR: u64 = 2;

fn repo() -> RepoSlug {
    RepoSlug::parse("acme/app").unwrap()
}

fn key() -> CheckSigningKey {
    CheckSigningKey::from_pkcs8(&CheckSigningKey::generate_pkcs8().unwrap()).unwrap()
}

fn schedule(check_id: &str) -> Value {
    json!({
        "version": 1, "op": "schedule", "repo": "acme/app", "issue": ANCHOR, "check_id": check_id,
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "target_issue": 7,
        "spec": {
            "probe": "telemetry", "view": "step.latency", "judge_mode": "never",
            "on_pass": "comment_issue", "on_fail": "notify_only",
            "assertions": [{"metric": "p95_ms", "op": "lte", "value": 41.5}]
        }
    })
}

fn cancel(check_id: &str) -> Value {
    json!({"version": 1, "op": "cancel", "repo": "acme/app", "issue": ANCHOR, "check_id": check_id})
}

fn result(schedule: &Value) -> Value {
    json!({
        "version": 1, "repo": "acme/app", "issue": ANCHOR, "check_id": schedule["check_id"],
        "schedule_digest": canonical_json_digest(schedule), "verdict": "passed",
        "evaluated_at": "2027-01-11T00:00:00Z", "observed": {"p95_ms": 40, "fresh": true}
    })
}

fn edited(record: &Value, field: &str, value: Value) -> Value {
    let mut record = record.clone();
    record[field] = value;
    record
}

fn comment(id: u64, body: impl Into<String>, app: Option<u64>) -> Value {
    json!({
        "id": id, "body": body.into(), "updated_at": "2027-01-09T00:00:00Z",
        "performed_via_github_app": app.map(|id| json!({"id": id}))
    })
}

#[test]
fn a_signed_record_verifies_only_unchanged_for_its_repo_anchor_and_key() {
    let key = key();
    let public: CheckPublicKey = key.public_key().parse().unwrap();
    for record in [schedule("slow-step"), cancel("slow-step")] {
        let marker = sign_check_marker(&key, &record).unwrap();
        assert!(!marker.contains('\n'));
        let verified = verify_check_marker(&public, &repo(), ANCHOR, &marker).unwrap();
        assert_eq!(verified.payload, record);
        assert_eq!(verified.digest, canonical_json_digest(&record));
        let other_case = RepoSlug::parse("Acme/App").unwrap();
        assert!(verify_check_marker(&public, &other_case, ANCHOR, &marker).is_ok());

        let other_repo = RepoSlug::parse("acme/other").unwrap();
        let stranger: CheckPublicKey = self::key().public_key().parse().unwrap();
        for (case, outcome, expected) in [
            (
                "another repository",
                verify_check_marker(&public, &other_repo, ANCHOR, &marker),
                CheckError::WrongRepo,
            ),
            (
                "another anchor",
                verify_check_marker(&public, &repo(), 3, &marker),
                CheckError::WrongAnchor,
            ),
            (
                "another key",
                verify_check_marker(&stranger, &repo(), ANCHOR, &marker),
                CheckError::Signature,
            ),
        ] {
            assert_eq!(outcome.unwrap_err(), expected, "{case}");
        }

        let (_, signature) = marker.split_once(" sig=").unwrap();
        for (field, value) in [
            ("op", json!("cancel")),
            ("op", json!("schedule")),
            ("repo", json!("acme/other")),
            ("issue", json!(3)),
            ("check_id", json!("other")),
            ("not_before", json!("2027-01-09T00:00:00Z")),
            ("deadline", json!("2028-01-12T00:00:00Z")),
            ("target_issue", json!(8)),
            ("spec", json!({"probe": "reminder"})),
        ] {
            let tampered = edited(&record, field, value);
            if tampered == record {
                continue;
            }
            let payload = URL_SAFE_NO_PAD.encode(canonical_bytes(&tampered).unwrap());
            let marker = format!("<!-- foreman-check:v1 payload={payload} sig={signature}");
            let outcome = verify_check_marker(&public, &repo(), ANCHOR, &marker);
            assert_eq!(outcome.unwrap_err(), CheckError::Signature, "{field}");
        }
    }
}

#[test]
fn a_valid_signature_does_not_excuse_an_invalid_record_or_marker() {
    let key = key();
    let public: CheckPublicKey = key.public_key().parse().unwrap();
    let verify = |marker: &str| verify_check_marker(&public, &repo(), ANCHOR, marker);
    let good = schedule("slow-step");
    for record in [
        edited(&good, "version", json!(2)),
        edited(&good, "note", json!("prose")),
        edited(&good, "deadline", json!("2027-01-09T23:59:59Z")),
        edited(&good, "spec", json!({"probe": "shell"})),
    ] {
        assert!(sign_check_marker(&key, &record).is_err(), "{record}");
        let bytes = canonical_bytes(&record).unwrap();
        let outcome = verify(&sign_payload(&key, &bytes));
        assert!(matches!(outcome, Err(CheckError::Invalid(_))), "{record}");
    }
    let bytes = canonical_bytes(&good).unwrap();
    let pretty = serde_json::to_vec_pretty(&good).unwrap();
    let mut repeated_key = br#"{"check_id":"other","#.to_vec();
    repeated_key.extend_from_slice(&bytes[1..]);
    for payload in [pretty, repeated_key] {
        let outcome = verify(&sign_payload(&key, &payload));
        assert!(matches!(outcome, Err(CheckError::Malformed(_))));
    }

    let marker = sign_payload(&key, &bytes);
    assert!(verify(&marker).is_ok());
    for broken in [
        format!("{marker}\n"),
        format!("{marker} @someone"),
        marker.replace(" sig=", "  sig="),
        marker.replace(" sig=", "\nsig="),
        marker.replace(" -->", " extra=1 -->"),
        marker.replace("foreman-check:v1", "foreman-check:v2"),
        marker.replace("payload=", "payload=="),
    ] {
        let outcome = verify(&broken);
        assert!(
            matches!(outcome, Err(CheckError::Malformed(_))),
            "{broken:?}"
        );
    }

    for raw in ["", "ed25519:", "ed25519:AAAA", "rsa:AAAA"] {
        assert!(raw.parse::<CheckPublicKey>().is_err(), "{raw:?}");
    }
}

#[test]
fn a_schedule_exposes_its_optional_context() {
    let bare = schedule("a");
    let mut described = edited(&bare, "summary", json!("Watch p95"));
    described["refs"] = json!({"pr": 5, "doc": "docs/a.md"});
    let refs = CheckRefs {
        pr: Some(5),
        issue: None,
        commit: None,
        doc: Some("docs/a.md".to_owned()),
    };
    for (record, summary, refs) in [
        (bare, None, None),
        (described, Some("Watch p95".to_owned()), Some(refs)),
    ] {
        let CheckRecord::Schedule(parsed) = CheckRecord::parse(&record).unwrap() else {
            panic!("{record}");
        };
        assert_eq!((parsed.summary, parsed.refs), (summary, refs));
    }
}

#[test]
fn observed_tokens_match_the_result_schema() {
    for (value, valid) in [
        ("timed_out".to_owned(), true),
        ("a".repeat(64), true),
        ("a".repeat(65), false),
        (String::new(), false),
        ("Success".to_owned(), false),
        ("looks fine".to_owned(), false),
        ("a\n".to_owned(), false),
    ] {
        assert_eq!(is_observed_token(&value), valid, "{value:?}");
        let record = edited(&result(&schedule("a")), "observed", json!({"m": value}));
        assert_eq!(validate_check_result(&record).is_ok(), valid, "{value:?}");
    }
}

#[test]
fn a_result_carries_only_the_evidence_its_schedule_allows() {
    let key = key();
    let public: CheckPublicKey = key.public_key().parse().unwrap();
    let probe = |probe: &str, inputs: Value| {
        let mut spec = json!({
            "probe": probe, "judge_mode": "never",
            "on_pass": "record_only", "on_fail": "notify_only"
        });
        for (name, value) in inputs.as_object().unwrap() {
            spec[name] = value.clone();
        }
        edited(&schedule("a"), "spec", spec)
    };
    let assertions = json!([
        {"metric": "conclusion", "op": "ne", "value": "failure"},
        {"metric": "conclusion", "op": "ne", "value": "cancelled"}
    ]);
    let github = |target| {
        probe(
            "github",
            json!({"target": target, "assertions": assertions}),
        )
    };
    let telemetry = probe(
        "telemetry",
        json!({"view": "step.latency", "assertions": assertions}),
    );
    let check_run = github(json!({"kind": "check_run", "name": "CI"}));
    let issue = github(json!({"kind": "issue", "number": 3}));
    let pr = github(json!({"kind": "pr", "number": 3}));
    let commit = github(json!({"kind": "commit", "sha": "abc1234"}));
    let reminder = probe("reminder", json!({}));
    let sample = |key: &str, value: Value| {
        let mut sample = json!({"sampled_at": "2027-01-11T00:00:00Z"});
        sample[key] = value;
        ("sample", sample)
    };
    let timed = sample("data_day", json!("2027-01-10"));
    let run = sample("run_id", json!(91));
    let sha = sample("deployed_sha", json!("abc1234"));
    let deployed = sample("deployed_at", json!("2027-01-10T00:00:00Z"));
    let token = ("observed", json!({"conclusion": "success"}));
    let unasserted = ("observed", json!({"conclusion": "success", "other": "x"}));
    let scalars = ("observed", json!({"other": 1, "fresh": true}));

    for (case, schedule, (field, value), valid) in [
        ("token for a repeated metric", &telemetry, &token, true),
        ("unasserted token", &telemetry, &unasserted, false),
        ("unasserted scalars", &telemetry, &scalars, true),
        ("token on a reminder", &reminder, &token, false),
        ("scalars on a reminder", &reminder, &scalars, true),
        ("sample on a reminder", &reminder, &timed, false),
        ("telemetry sample", &telemetry, &timed, true),
        ("telemetry deployed_sha", &telemetry, &sha, true),
        ("telemetry deployed_at", &telemetry, &deployed, true),
        ("telemetry run_id", &telemetry, &run, false),
        ("check_run sample", &check_run, &timed, true),
        ("check_run run_id", &check_run, &run, true),
        ("github deployed_sha", &check_run, &sha, false),
        ("github deployed_at", &check_run, &deployed, false),
        ("issue run_id", &issue, &run, false),
        ("pr run_id", &pr, &run, false),
        ("commit run_id", &commit, &run, false),
    ] {
        let result = edited(&result(schedule), field, value.clone());
        let digest = canonical_json_digest(schedule);
        let bound = ("a", digest.as_str());
        match verify_check_result_for_schedule(&repo(), ANCHOR, bound, schedule, &result) {
            Ok(verdict) => assert!(valid && verdict == CheckVerdict::Passed, "{case}"),
            Err(CheckError::Invalid(_)) => assert!(!valid, "{case}"),
            Err(error) => panic!("{case}: {error}"),
        }

        let signed = sign_check_marker(&key, schedule).unwrap();
        let posted = render_result_marker(&result).unwrap();
        let comments = [comment(1, signed, None), comment(2, posted, Some(APP))];
        let comments = decode_issue_comments(&comments).unwrap();
        let history = fold_check_history(&repo(), ANCHOR, &comments, &public, APP);
        let (state, flagged) = if valid {
            (CheckState::Completed, vec![])
        } else {
            (CheckState::Scheduled, vec![2])
        };
        assert_eq!(history.checks[0].summary.state, state, "{case}");
        let anomalies: Vec<_> = history.anomalies.iter().map(|a| a.comment_id).collect();
        assert_eq!(anomalies, flagged, "{case}");
    }
}

#[test]
fn comments_decode_only_when_every_field_is_well_formed() {
    let good = comment(5, "text", Some(APP));
    let decoded = decode_issue_comments(&[good.clone(), comment(6, "", None)]).unwrap();
    assert_eq!((decoded[0].id.get(), decoded[0].app_id()), (5, Some(APP)));
    assert_eq!(decoded[1].app_id(), None);
    for (field, value) in [
        ("id", json!(0)),
        ("id", json!("5")),
        ("id", Value::Null),
        ("body", Value::Null),
        ("updated_at", json!("yesterday")),
        ("updated_at", Value::Null),
        ("performed_via_github_app", json!({})),
        ("performed_via_github_app", json!({"id": 0})),
    ] {
        let comments = [comment(6, "", None), edited(&good, field, value.clone())];
        assert!(decode_issue_comments(&comments).is_err(), "{field}={value}");
    }
    assert!(decode_issue_comments(&[good.clone(), good]).is_err());
}

#[test]
fn history_folds_to_one_trusted_state_per_check() {
    let key = key();
    let public: CheckPublicKey = key.public_key().parse().unwrap();
    let sign = |record: &Value| sign_check_marker(&key, record).unwrap();
    let app = Some(APP);
    let first = schedule("a");
    let later = edited(&first, "deadline", json!("2029-01-12T00:00:00Z"));
    let forged = sign_check_marker(&self::key(), &later).unwrap();
    let original = (sign(&first), app);
    let replaced = (sign(&later), app);
    let withdrawn = (sign(&cancel("a")), None);

    let result = result(&first);
    let passed = render_result_marker(&result).unwrap();
    let failed = render_result_marker(&edited(&result, "verdict", json!("failed"))).unwrap();
    let other_terms = edited(&result, "schedule_digest", json!("a".repeat(64)));
    let other_terms = render_result_marker(&other_terms).unwrap();
    let mislabelled = passed.replace(" id=a ", " id=b ");
    let twice = format!("{passed}\n{passed}");
    let accepted = (passed.clone(), app);

    let scheduled = (CheckState::Scheduled, None);
    let cancelled = (CheckState::Cancelled, None);
    let completed = (CheckState::Completed, Some(CheckVerdict::Passed));
    for (case, comments, expected, flagged) in [
        (
            "prose is ignored",
            vec![("hello".to_owned(), None), original.clone()],
            scheduled,
            vec![],
        ),
        (
            "the first schedule is immutable",
            vec![original.clone(), replaced],
            scheduled,
            vec![2],
        ),
        (
            "a forged schedule is flagged",
            vec![(forged, None), original.clone()],
            scheduled,
            vec![1],
        ),
        (
            "a cancellation lasts",
            vec![original.clone(), withdrawn.clone()],
            cancelled,
            vec![],
        ),
        (
            "a cancelled check cannot be replayed",
            vec![withdrawn.clone(), original.clone()],
            cancelled,
            vec![],
        ),
        (
            "the App's result completes the check",
            vec![original.clone(), accepted.clone()],
            completed,
            vec![],
        ),
        (
            "the first result stands",
            vec![original.clone(), accepted.clone(), (failed, app)],
            completed,
            vec![3],
        ),
        (
            "a cancellation after the result is late",
            vec![original.clone(), accepted.clone(), withdrawn.clone()],
            completed,
            vec![3],
        ),
        (
            "a result after the cancellation is late",
            vec![original.clone(), withdrawn, accepted],
            cancelled,
            vec![3],
        ),
        (
            "a user's result is refused",
            vec![original.clone(), (passed.clone(), None)],
            scheduled,
            vec![2],
        ),
        (
            "another App's result is refused",
            vec![original.clone(), (passed, Some(9))],
            scheduled,
            vec![2],
        ),
        (
            "a result for other terms is refused",
            vec![original.clone(), (other_terms, app)],
            scheduled,
            vec![2],
        ),
        (
            "a mislabelled result is refused",
            vec![original.clone(), (mislabelled, app)],
            scheduled,
            vec![2],
        ),
        (
            "two markers in one comment are refused",
            vec![original, (twice, app)],
            scheduled,
            vec![2],
        ),
    ] {
        let mut raw: Vec<_> = (1..)
            .zip(comments)
            .map(|(id, (body, app))| comment(id, format!("{body}\r\n\r\nSummary"), app))
            .collect();
        raw.reverse();
        let comments = decode_issue_comments(&raw).unwrap();
        let history = fold_check_history(&repo(), ANCHOR, &comments, &public, APP);
        let [check] = &history.checks[..] else {
            panic!("{case}: {history:?}");
        };
        let state = (check.summary.state, check.summary.verdict);
        assert_eq!(state, expected, "{case}");
        assert_eq!(check.schedule, first, "{case}");
        let anomalies: Vec<_> = history.anomalies.iter().map(|a| a.comment_id).collect();
        assert_eq!(anomalies, flagged, "{case}: {history:?}");
    }

    let orphan = decode_issue_comments(&[comment(1, sign(&cancel("gone")), None)]).unwrap();
    let history = fold_check_history(&repo(), ANCHOR, &orphan, &public, APP);
    assert!(history.checks.is_empty());
    assert_eq!(history.anomalies[0].check_id.as_deref(), Some("gone"));
}
