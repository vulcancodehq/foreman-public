use foreman_contract::check::{CheckSigningKey, render_result_marker, sign_check_marker};
use foreman_coordinatord::engine::Engine;
use foreman_coordinatord::judge::JudgeError;
use serde_json::{Value, json};

use crate::daemon::inspected;
use crate::support::{BUG, FOREMAN_APP, HEAD, NOW, Outcome, PR, REPO, World, check, issue};

const ANCHOR: u64 = 2;
const TARGET: u64 = 7;
const INTERVAL: i64 = 60;
const RETRY: i64 = 900;
const DAY: i64 = 86_400;
const EARLIER: &str = "2027-01-15T07:00:00Z";
const OPENS: &str = "2027-01-15T07:30:00Z";
const LATER: &str = "2027-01-15T07:45:00Z";
const CLOSES: &str = "2027-01-16T08:00:00Z";
const MARKER: &str = "<!-- foreman: observations issue -->";

struct Host {
    world: World,
    key: CheckSigningKey,
}

fn merge(mut base: Value, fields: &Value) -> Value {
    for (key, value) in fields.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

fn new_key() -> CheckSigningKey {
    CheckSigningKey::from_pkcs8(&CheckSigningKey::generate_pkcs8().unwrap()).unwrap()
}

fn reminder() -> Value {
    json!({"probe": "reminder", "judge_mode": "never", "on_pass": "notify", "on_fail": "notify_only"})
}

fn telemetry(fields: &Value) -> Value {
    let spec = json!({
        "probe": "telemetry", "view": "step", "judge_mode": "never", "on_pass": "record_only",
        "on_fail": "notify_only", "assertions": [{"metric": "p95_ms", "op": "lte", "value": 40}],
    });
    merge(spec, fields)
}

fn sample(fields: &Value) -> Value {
    let sample = json!({
        "view": "step", "sampled_at": "2027-01-15T07:59:00Z",
        "finish_at": "2027-01-15T07:50:00Z",
        "metrics": {"p95_ms": 35.5, "skipped": true, "host": "free prose"},
    });
    merge(sample, fields)
}

fn schedule(check_id: &str, spec: Value) -> Value {
    json!({
        "version": 1, "op": "schedule", "repo": REPO, "issue": ANCHOR, "check_id": check_id,
        "not_before": OPENS, "deadline": CLOSES, "spec": spec,
    })
}

fn cancel(check_id: &str) -> Value {
    json!({"version": 1, "op": "cancel", "repo": REPO, "issue": ANCHOR, "check_id": check_id})
}

fn targeted(check_id: &str) -> Value {
    let spec = telemetry(&json!({"on_pass": "comment_issue"}));
    merge(schedule(check_id, spec), &json!({"target_issue": TARGET}))
}

fn judged(check_id: &str, fields: &Value) -> Value {
    let spec = merge(json!({"judge_mode": "always"}), fields);
    schedule(check_id, telemetry(&spec))
}

fn filing(check_id: &str, fields: &Value) -> Value {
    let spec = merge(json!({"on_fail": "file_issue"}), fields);
    schedule(check_id, telemetry(&spec))
}

fn over_budget() -> Value {
    sample(&json!({"metrics": {"p95_ms": 90}}))
}

impl Host {
    /// A host that may file the Bugs of `records`, and reads telemetry over the budget.
    fn allowing(records: &[Value]) -> Self {
        let mut host = Self::with(records);
        let terms = json!({
            "allow_issue_filing": true, "filing_area": "web", "filing_priority": "p2",
        });
        host.world.checks = merge(host.world.checks.clone(), &terms);
        host.world.facts().telemetry = over_budget();
        host
    }

    /// The issue that the posted result names, as filed and as linked.
    fn named_issues(&self) -> [Option<u64>; 2] {
        let facts = self.world.facts();
        let calls = facts
            .calls
            .iter()
            .filter(|(op, _)| op == "check.record_outcome");
        let mut posted = calls.filter(|(_, params)| params["delivery"]["mode"] == "anchor_only");
        let result = &posted.next().unwrap().1["result"];
        ["filed_issue", "linked_issue"].map(|key| result[key].as_u64())
    }

    fn signed_by(key: CheckSigningKey) -> Self {
        let mut world = World::new();
        world.checks = json!({
            "enabled": true, "founder_public_key": key.public_key(), "max_daily_check_wakes": 2,
            "ready_poll_interval_secs": INTERVAL,
            "telemetry_snapshot_url": format!("{}/telemetry", world.web_uri()),
        });
        world.answer(|_| Ok(json!({"verdict": "pass", "reason_code": "consistent"})));
        {
            let mut facts = world.facts();
            facts.repo_config.push_str("observations_issue: 2\n");
            for (number, body) in [(ANCHOR, MARKER), (TARGET, "checklist")] {
                let fields = json!({"locked": false, "updated_at": EARLIER});
                let row = merge(issue(number, "Permanent", &[], body), &fields);
                facts.issues.insert(number, row);
            }
            facts.telemetry = sample(&json!({}));
        }
        Self { world, key }
    }

    fn new() -> Self {
        Self::signed_by(new_key())
    }

    fn with(records: &[Value]) -> Self {
        let host = Self::new();
        for record in records {
            host.post(record, EARLIER);
        }
        host
    }

    fn marker(&self, record: &Value) -> String {
        sign_check_marker(&self.key, record).unwrap()
    }

    fn post(&self, record: &Value, updated_at: &str) -> u64 {
        let body = self.marker(record);
        let mut facts = self.world.facts();
        facts.comment(ANCHOR, &body, None, updated_at)
    }

    fn set_issue(&self, number: u64, field: &str, value: Value) {
        self.world.facts().issues.get_mut(&number).unwrap()[field] = value;
    }

    fn next_outcomes(&self, outcomes: &[Outcome]) {
        self.world.facts().outcomes.extend(outcomes);
    }

    fn poll(&self, engine: &Engine) {
        self.world.pass(engine).unwrap();
        self.world.clock.advance(INTERVAL);
    }

    fn report(&self, engine: &Engine) -> Value {
        let report = self.world.rt.block_on(engine.inspect(None)).unwrap();
        report["checks"].clone()
    }

    fn row(&self, engine: &Engine, check_id: &str) -> Value {
        let report = self.report(engine);
        let mut rows = report["scheduled"].as_array().unwrap().iter();
        let row = rows.find(|row| row["check_id"] == check_id);
        row.cloned().unwrap_or_default()
    }

    /// The delivery modes that were requested so far.
    fn deliveries(&self) -> Vec<String> {
        let facts = self.world.facts();
        let calls = facts.calls.iter();
        calls
            .filter(|(op, _)| op == "check.record_outcome")
            .map(|(_, params)| params["delivery"]["mode"].as_str().unwrap().to_owned())
            .collect()
    }

    fn messages(&self) -> Vec<String> {
        self.world.facts().telegram.clone()
    }
}

#[test]
fn a_reminder_fires_once_and_an_unchanged_anchor_costs_one_conditional_read() {
    let host = Host::new();
    let opens = json!({"not_before": "2027-01-15T08:02:00Z"});
    host.post(&merge(schedule("backtest", reminder()), &opens), EARLIER);
    let engine = host.world.started();
    host.poll(&engine);
    host.poll(&engine);
    assert_eq!(host.row(&engine, "backtest")["state"], "pending");
    assert_eq!(host.world.facts().comment_reads.len(), 1);
    assert_eq!(host.world.facts().unmodified_reads, 1);
    assert!(host.messages().is_empty());

    for _ in 0..3 {
        host.poll(&engine);
    }
    assert_eq!(host.messages(), ["foreman check_reminder\nissue 2"]);
    assert_eq!(host.deliveries(), ["anchor_only"]);
    let row = host.row(&engine, "backtest");
    let ended = [
        &row["state"],
        &row["verdict"],
        &row["anchor_delivery_state"],
    ];
    assert_eq!(ended, ["completed", "passed", "delivered"]);
    assert_eq!(row["sample"], Value::Null);
    let reads = host.world.facts().comment_reads.clone();
    assert!(
        reads[1].contains("since=2027-01-15T06%3A59%3A00Z"),
        "{reads:?}"
    );
}

#[test]
fn checks_that_are_absent_or_disabled_read_nothing() {
    for checks in [Value::Null, json!({"enabled": false})] {
        let mut host = Host::with(&[schedule("idle", reminder())]);
        host.world.checks = checks;
        let engine = host.world.started();
        host.poll(&engine);
        assert!(host.world.facts().comment_reads.is_empty());
        assert!(host.messages().is_empty() && host.deliveries().is_empty());
    }
}

#[test]
fn records_beyond_the_first_hundred_comments_count() {
    let host = Host::new();
    let chatter = |count: usize| {
        for _ in 0..count {
            let mut facts = host.world.facts();
            facts.comment(ANCHOR, "chatter", None, EARLIER);
        }
    };
    chatter(150);
    host.post(&schedule("kept", reminder()), EARLIER);
    host.post(&schedule("dropped", reminder()), EARLIER);
    chatter(120);
    host.post(&cancel("dropped"), LATER);
    let engine = host.world.started();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "kept")["state"], "completed");
    assert_eq!(host.row(&engine, "dropped")["state"], "cancelled");

    let waits = json!({"not_before": CLOSES});
    host.post(&merge(schedule("late", reminder()), &waits), LATER);
    host.poll(&engine);
    assert_eq!(host.row(&engine, "late")["state"], "pending");
    host.post(&cancel("late"), "2027-01-15T08:02:00Z");
    host.poll(&engine);
    assert_eq!(host.row(&engine, "late")["state"], "cancelled");
}

#[test]
fn an_unusable_anchor_suspends_checks_once_and_leaves_lanes_alone() {
    for (case, field, broken, sound) in [
        ("closed", "state", json!("closed"), json!("open")),
        ("locked", "locked", json!(true), json!(false)),
        ("unmarked", "body", json!("backlog work"), json!(MARKER)),
        ("a pull request", "pull_request", json!({}), Value::Null),
        ("malformed", "state", json!(7), json!("open")),
    ] {
        let host = Host::with(&[schedule("held", telemetry(&json!({})))]);
        host.world.facts().telemetry = Value::Null;
        let engine = host.world.started();
        host.poll(&engine);
        host.set_issue(ANCHOR, field, broken);
        {
            let mut facts = host.world.facts();
            facts.telemetry = sample(&json!({}));
            facts.refined("web/server/listing.ts#readPage");
        }
        host.post(&schedule("new", reminder()), LATER);
        host.poll(&engine);
        host.poll(&engine);
        assert_eq!(host.row(&engine, "held")["state"], "pending", "{case}");
        assert_eq!(host.row(&engine, "new"), Value::Null, "{case}");
        assert!(host.deliveries().is_empty(), "{case}");
        assert_eq!(host.world.facts().launches(), 1, "{case}");
        assert_eq!(host.world.alerts(), ["check_needs_founder"], "{case}");

        host.set_issue(ANCHOR, field, sound);
        host.poll(&engine);
        assert_eq!(host.row(&engine, "held")["verdict"], "passed", "{case}");
        assert_eq!(host.row(&engine, "new")["state"], "completed", "{case}");
    }
}

#[test]
fn a_truncated_or_malformed_comment_list_suspends_checks() {
    for (case, count, body) in [
        ("truncated", 1_000, json!("x")),
        ("malformed", 1, Value::Null),
    ] {
        let host = Host::with(&[schedule("due", reminder())]);
        for _ in 0..count {
            let mut facts = host.world.facts();
            facts.comment(ANCHOR, "x", None, EARLIER);
            let comments = facts.comments.get_mut(&ANCHOR).unwrap();
            comments.last_mut().unwrap()["body"] = body.clone();
        }
        let engine = host.world.started();
        host.poll(&engine);
        host.poll(&engine);
        assert_eq!(host.row(&engine, "due"), Value::Null, "{case}");
        let message = "foreman check_needs_founder\nreason check_read_failed\nissue 2";
        assert_eq!(host.messages(), [message], "{case}");

        let mut facts = host.world.facts();
        facts.comments.get_mut(&ANCHOR).unwrap().truncate(1);
        drop(facts);
        host.poll(&engine);
        assert_eq!(host.row(&engine, "due")["state"], "completed", "{case}");
    }
}

#[test]
fn an_anchor_that_outgrows_a_full_scan_suspends_checks() {
    let host = Host::new();
    for _ in 0..998 {
        let mut facts = host.world.facts();
        facts.comment(ANCHOR, "x", None, "2027-01-15T06:00:00Z");
    }
    host.post(&cancel("other"), EARLIER);
    let engine = host.world.started();
    host.poll(&engine);
    assert!(host.messages().is_empty());
    host.post(&schedule("due", reminder()), LATER);
    host.post(&schedule("extra", reminder()), LATER);
    host.poll(&engine);
    host.poll(&engine);
    assert_eq!(host.row(&engine, "due"), Value::Null);
    let message = "foreman check_needs_founder\nreason check_read_failed\nissue 2";
    assert_eq!(host.messages(), [message]);
    assert!(host.deliveries().is_empty());
}

#[test]
fn an_admitted_check_ignores_edits_and_a_deleted_cancellation_stays_in_force() {
    let waits = json!({"not_before": "2027-01-17T08:00:00Z", "deadline": "2027-01-18T08:00:00Z"});
    let terms = merge(schedule("fixed", reminder()), &waits);
    let host = Host::with(&[terms.clone(), merge(schedule("gone", reminder()), &waits)]);
    let cancelled = host.post(&cancel("gone"), EARLIER);
    let engine = host.world.started();
    host.poll(&engine);
    let digest = host.row(&engine, "fixed")["schedule_digest"].clone();
    assert!(digest.is_string());

    let edited = host.marker(&merge(terms, &json!({"not_before": OPENS})));
    {
        let mut facts = host.world.facts();
        let comments = facts.comments.get_mut(&ANCHOR).unwrap();
        comments[0]["body"] = json!(edited);
        comments[0]["updated_at"] = json!(LATER);
        comments.retain(|comment| comment["id"] != cancelled);
    }
    host.poll(&engine);
    host.world.clock.advance(DAY);
    host.poll(&engine);
    let engine = host.world.restart(engine);
    host.poll(&engine);
    let fixed = host.row(&engine, "fixed");
    assert_eq!(fixed["state"], "pending");
    assert_eq!(fixed["schedule_digest"], digest);
    assert_eq!(host.row(&engine, "gone")["state"], "cancelled");
    let anomalies = host.report(&engine)["anomalies"].clone();
    assert_eq!(anomalies.as_array().unwrap().len(), 1, "{anomalies}");
    assert!(host.messages().is_empty() && host.deliveries().is_empty());
}

#[test]
fn records_without_the_founders_authority_are_flagged_and_never_run() {
    let due = schedule("forged", reminder());
    for (case, fields, key) in [
        ("another key", json!({}), Some(new_key())),
        ("another repository", json!({"repo": "acme/other"}), None),
        ("another anchor", json!({"issue": 3}), None),
        ("the control issue", json!({"target_issue": 1}), None),
        ("the anchor", json!({"target_issue": ANCHOR}), None),
    ] {
        let host = Host::new();
        let record = merge(due.clone(), &fields);
        let key = key.as_ref().unwrap_or(&host.key);
        let body = sign_check_marker(key, &record).unwrap();
        host.world.facts().comment(ANCHOR, &body, None, EARLIER);
        let engine = host.world.started();
        host.poll(&engine);
        let report = host.report(&engine);
        assert_eq!(report["scheduled"], json!([]), "{case}");
        assert_eq!(report["anomalies"].as_array().unwrap().len(), 1, "{case}");
        assert!(host.messages().is_empty() && host.deliveries().is_empty());
    }
}

#[test]
fn a_check_signed_by_a_retired_key_is_not_run() {
    for advance in [0, 2 * DAY] {
        let waits = json!({"not_before": "2027-01-15T08:02:00Z"});
        let mut host = Host::with(&[merge(judged("old", &json!({})), &waits)]);
        let engine = host.world.started();
        host.poll(&engine);
        assert_eq!(host.row(&engine, "old")["state"], "pending");
        host.world.checks["founder_public_key"] = json!(new_key().public_key());
        host.world.clock.advance(2 * INTERVAL + advance);
        let engine = host.world.restart(engine);
        host.poll(&engine);
        host.poll(&engine);
        assert_eq!(host.row(&engine, "old")["state"], "pending");
        assert!(host.world.facts().telemetry_reads.is_empty());
        assert_eq!(host.world.wakes(), 0);
        assert!(host.deliveries().is_empty());
        let unverified = "foreman check_needs_founder\nreason check_unverified\nissue 2";
        assert_eq!(host.messages(), [unverified]);
    }
}

#[test]
fn a_check_past_its_deadline_expires_without_a_probe() {
    let host = Host::with(&[judged("missed", &json!({}))]);
    host.world.clock.advance(2 * DAY);
    let engine = host.world.started();
    host.poll(&engine);
    assert!(host.world.facts().telemetry_reads.is_empty());
    assert_eq!(host.world.wakes(), 0);
    assert_eq!(host.row(&engine, "missed")["verdict"], "expired");
    assert_eq!(host.messages(), ["foreman check_expired\nissue 2"]);
    assert_eq!(host.deliveries(), ["anchor_only"]);
}

#[test]
fn a_probe_that_ends_after_the_deadline_expires_the_check() {
    let host = Host::with(&[judged("slow", &json!({}))]);
    let engine = host.world.started();
    host.world.clock.set(NOW + DAY - 1);
    {
        let clock = host.world.clock.clone();
        let mut facts = host.world.facts();
        let late = json!({
            "sampled_at": "2027-01-16T08:00:05Z", "finish_at": "2027-01-16T08:00:04Z",
        });
        facts.telemetry = sample(&late);
        facts.during_telemetry = Some(Box::new(move || clock.advance(10)));
    }
    host.poll(&engine);
    assert_eq!(host.world.facts().telemetry_reads.len(), 1);
    assert_eq!(host.row(&engine, "slow")["verdict"], "expired");
    assert_eq!(host.world.wakes(), 0);
}

#[test]
fn a_reminder_that_only_records_sends_no_message() {
    let terms = merge(reminder(), &json!({"on_pass": "record_only"}));
    let host = Host::with(&[schedule("quiet", terms)]);
    let engine = host.world.started();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "quiet")["verdict"], "passed");
    assert_eq!(host.deliveries(), ["anchor_only"]);
    assert!(host.messages().is_empty());
}

#[test]
fn telemetry_counts_only_when_it_is_ready_and_fresh() {
    let asserts = |metric: &str, op: &str, value: Value| json!({"assertions": [{"metric": metric, "op": op, "value": value}]});
    let ready = |fields: &Value| json!({"ready_when": fields});
    let none = json!({});
    let day = json!({"data_day": "2027-01-14"});
    let unfinished = json!({"finish_at": null});
    let early = json!({"finish_at": "2027-01-15T07:10:00Z"});
    let after_opening = ready(&json!({"min_finish_at": OPENS}));
    let commit = ready(&json!({"deployed_sha": HEAD}));
    let live = ready(&json!({"deployed_before_start": "2027-01-15T07:31:00Z"}));
    let run = json!({
        "deployed_sha": HEAD, "deployed_at": "2027-01-15T07:31:00Z",
        "started_at": "2027-01-15T07:40:00Z",
    });
    let run_with = |fields: &Value| merge(run.clone(), fields);
    let deployed_late = run_with(&json!({"deployed_at": LATER}));
    let deployed_early = run_with(&json!({"deployed_at": OPENS}));
    let undated = run_with(&json!({"deployed_at": null}));
    let unstarted = run_with(&json!({"started_at": null}));
    let day_and_finish = ready(&merge(day.clone(), &json!({"min_finish_at": OPENS})));
    let measured = |value: Value| json!({"metrics": {"p95_ms": value}});
    let large = measured(json!(9_223_372_036_854_775_809_u64));
    let odd = measured(json!(9_007_199_254_740_993_u64));
    let even = measured(json!(9_007_199_254_740_992.0));
    let at = |sampled_at: &str| json!({"sampled_at": sampled_at});
    let within = |secs: u64| ready(&json!({"max_sample_age_secs": secs}));
    let (passed, failed) = (Some("passed"), Some("failed"));
    for (case, spec, snapshot, verdict) in [
        ("within budget", &none, &none, passed),
        (
            "over budget",
            &asserts("p95_ms", "lt", json!(35.5)),
            &none,
            failed,
        ),
        (
            "a boolean",
            &asserts("skipped", "eq", json!(true)),
            &none,
            passed,
        ),
        (
            "a string",
            &asserts("host", "ne", json!("free prose")),
            &none,
            failed,
        ),
        (
            "another type",
            &asserts("host", "gt", json!(1)),
            &none,
            Some("inconclusive"),
        ),
        ("no metric", &asserts("absent", "eq", json!(1)), &none, None),
        ("another view", &none, &json!({"view": "other"}), None),
        ("an unknown field", &none, &json!({"query": "up"}), None),
        ("a run id", &none, &json!({"run_id": 5}), None),
        ("a future sample", &none, &at(CLOSES), None),
        (
            "a sample of this second",
            &none,
            &at("2027-01-15T08:00:00.900Z"),
            passed,
        ),
        (
            "a sample of the next second",
            &none,
            &at("2027-01-15T08:00:01Z"),
            None,
        ),
        (
            "the same large integer",
            &asserts("p95_ms", "eq", json!(9_223_372_036_854_775_809_u64)),
            &large,
            passed,
        ),
        (
            "another large integer",
            &asserts("p95_ms", "eq", json!(9_223_372_036_854_775_808_u64)),
            &large,
            failed,
        ),
        (
            "a negative integer",
            &asserts("p95_ms", "gt", json!(-1)),
            &large,
            passed,
        ),
        (
            "an integer above a near float",
            &asserts("p95_ms", "lte", json!(9_007_199_254_740_992.0)),
            &odd,
            failed,
        ),
        (
            "a float below a near integer",
            &asserts("p95_ms", "lt", json!(9_007_199_254_740_993_u64)),
            &even,
            passed,
        ),
        (
            "an integer below a fraction",
            &asserts("p95_ms", "lt", json!(-1.5)),
            &measured(json!(-2)),
            passed,
        ),
        (
            "an integer above a negative fraction",
            &asserts("p95_ms", "gt", json!(-1.5)),
            &measured(json!(-1)),
            passed,
        ),
        ("a day-old sample", &none, &at("2027-01-14T07:59:59Z"), None),
        ("a stale sample", &within(59), &none, None),
        ("a fresh sample", &within(60), &none, passed),
        (
            "a sample of an inexpressible year",
            &within(100_000_000_000),
            &at("-0001-01-01T00:00:00Z"),
            None,
        ),
        ("a run before the window", &none, &early, None),
        ("a run without an end", &none, &unfinished, None),
        ("an unfinished run", &after_opening, &unfinished, None),
        ("a finished run", &after_opening, &none, passed),
        (
            "the data day",
            &ready(&day),
            &merge(unfinished.clone(), &day),
            passed,
        ),
        (
            "the data day of an early run",
            &ready(&day),
            &merge(early.clone(), &day),
            None,
        ),
        (
            "the data day without the required end",
            &day_and_finish,
            &merge(unfinished.clone(), &day),
            None,
        ),
        (
            "another data day",
            &ready(&day),
            &json!({"data_day": "2027-01-13"}),
            None,
        ),
        ("the commit", &commit, &run, passed),
        ("no commit", &commit, &none, None),
        ("a late commit", &commit, &deployed_late, None),
        ("a commit of unknown age", &commit, &undated, None),
        ("a commit without a start", &commit, &unstarted, None),
        ("live before the start", &live, &run, passed),
        ("live after the start", &live, &deployed_late, None),
        ("live since an unknown time", &live, &undated, None),
        ("live without a start", &live, &unstarted, None),
        ("an older deployment", &live, &deployed_early, None),
    ] {
        let host = Host::with(&[schedule("step", telemetry(spec))]);
        host.world.facts().telemetry = sample(snapshot);
        let engine = host.world.started();
        host.poll(&engine);
        let row = host.row(&engine, "step");
        assert_eq!(row["verdict"], json!(verdict), "{case}: {row}");
        let waits = row["last_error"].is_string();
        assert_eq!(waits, verdict.is_none(), "{case}: {row}");
        assert_eq!(host.world.facts().telemetry_reads, ["view=step"], "{case}");
        let alerts: &[&str] = match verdict {
            Some("failed") => &["check_needs_founder"],
            Some("inconclusive") => &["check_inconclusive"],
            _ => &[],
        };
        assert_eq!(host.world.alerts(), alerts, "{case}");
        assert!(!row["observed"].to_string().contains("prose"), "{case}");
    }
}

#[test]
fn a_telemetry_result_keeps_asserted_tokens_and_valid_provenance() {
    let asserts = |metrics: &[&str]| {
        let assertions = metrics
            .iter()
            .map(|metric| json!({"metric": metric, "op": "ne", "value": "x"}));
        json!({"assertions": assertions.collect::<Vec<_>>()})
    };
    let metrics = json!({
        "stage": "blue-green", "host": "free prose", "link": "https://evil.example",
        "long": "a".repeat(65), "longest": "a".repeat(64), "other": "unasserted", "p95_ms": 35.5,
    });
    let bare = json!({
        "sampled_at": "2027-01-15T07:59:00Z", "finish_at": "2027-01-15T07:50:00Z",
    });
    let run = json!({
        "started_at": "2027-01-15T07:40:00Z", "deployed_at": "2027-01-15T07:31:00Z",
        "data_day": "2027-01-14", "deployed_sha": HEAD,
    });
    let full = merge(bare.clone(), &run);
    let fractional = merge(run, &json!({"sampled_at": "2027-01-15T07:59:00.250Z"}));
    let malformed = json!({
        "started_at": "+12027-01-15T07:40:00Z", "data_day": "2027-02-30",
        "deployed_sha": "ABCDEF0",
    });
    for (case, asserted, fields, observed, provenance) in [
        (
            "tokens",
            &["stage", "stage", "longest", "p95_ms"][..],
            &fractional,
            json!({"stage": "blue-green", "longest": "a".repeat(64), "p95_ms": 35.5}),
            &full,
        ),
        (
            "strings that are not tokens",
            &["host", "link", "long"],
            &json!({}),
            json!({}),
            &bare,
        ),
        (
            "malformed provenance",
            &["stage"],
            &malformed,
            json!({"stage": "blue-green"}),
            &bare,
        ),
    ] {
        let host = Host::with(&[schedule("step", telemetry(&asserts(asserted)))]);
        let snapshot = merge(sample(fields), &json!({"metrics": metrics.clone()}));
        host.world.facts().telemetry = snapshot;
        let engine = host.world.started();
        host.poll(&engine);
        let row = host.row(&engine, "step");
        assert_eq!(row["state"], "completed", "{case}: {row}");
        assert_eq!(row["observed"], observed, "{case}");
        assert_eq!(&row["sample"], provenance, "{case}");
    }
}

#[test]
fn a_github_result_names_its_check_run_but_no_deployment() {
    let run = json!({"kind": "check_run", "name": "nightly"});
    let pull = json!({"kind": "pr", "number": PR});
    let ticket = json!({"kind": "issue", "number": TARGET});
    let none = json!({});
    let ended = json!({"started_at": OPENS, "finish_at": LATER});
    let numbered = merge(ended.clone(), &json!({"run_id": 91}));
    for (target, run_id, metric, token, provenance) in [
        (&run, 91, "conclusion", "success", &numbered),
        (&run, 0, "conclusion", "success", &ended),
        (&pull, 91, "state", "open", &none),
        (&ticket, 91, "state", "open", &none),
    ] {
        let spec = json!({
            "probe": "github", "judge_mode": "never", "on_pass": "notify", "target": target,
            "on_fail": "notify_only",
            "assertions": [{"metric": metric, "op": "eq", "value": token}],
        });
        let host = Host::with(&[schedule("state", spec)]);
        {
            let mut facts = host.world.facts();
            facts.open_pull();
            let fields = json!({
                "id": run_id, "started_at": OPENS, "completed_at": LATER, "head_sha": HEAD,
            });
            facts.checks = vec![merge(check("nightly", 5, "success"), &fields)];
        }
        let engine = host.world.started();
        host.poll(&engine);
        let row = host.row(&engine, "state");
        assert_eq!(row["observed"], json!({metric: token}), "{target}: {row}");
        let sampled_at = json!({"sampled_at": "2027-01-15T08:00:00Z"});
        let provenance = merge(provenance.clone(), &sampled_at);
        assert_eq!(row["sample"], provenance, "{target} {run_id}");
    }
}

#[test]
fn an_oversized_snapshot_is_refused() {
    let host = Host::with(&[schedule("step", telemetry(&json!({})))]);
    let mut metrics = json!({"p95_ms": 1});
    for index in 0..30_000 {
        metrics[format!("m{index}")] = json!(1);
    }
    host.world.facts().telemetry = sample(&json!({"metrics": metrics}));
    let engine = host.world.started();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "step")["state"], "pending");
}

#[test]
fn github_targets_are_read_as_scalar_metrics() {
    let pull = json!({"kind": "pr", "number": PR});
    let run = json!({"kind": "check_run", "name": "nightly"});
    let ticket = json!({"kind": "issue", "number": TARGET});
    let missing_pull = json!({"kind": "pr", "number": 999});
    let missing_run = json!({"kind": "check_run", "name": "absent"});
    for (target, metric, value, verdict) in [
        (&pull, "merged", json!(true), Some("passed")),
        (&pull, "state", json!("open"), Some("failed")),
        (&run, "conclusion", json!("success"), Some("passed")),
        (&run, "app_id", json!(6), Some("failed")),
        (&ticket, "open", json!(true), Some("passed")),
        (&missing_pull, "merged", json!(true), None),
        (&missing_run, "app_id", json!(5), None),
    ] {
        let spec = json!({
            "probe": "github", "judge_mode": "never", "on_pass": "notify", "target": target,
            "on_fail": "notify_only", "assertions": [{"metric": metric, "op": "eq", "value": value}],
        });
        let host = Host::with(&[schedule("state", spec)]);
        {
            let mut facts = host.world.facts();
            facts.open_pull();
            let merged = json!({
                "state": "closed", "merged": true, "merged_at": EARLIER, "merge_commit_sha": HEAD,
            });
            let pull = facts.pulls.remove(&PR).unwrap();
            facts.pulls.insert(PR, merge(pull, &merged));
            let times = json!({"started_at": OPENS, "completed_at": LATER, "head_sha": HEAD});
            facts.checks = vec![merge(check("nightly", 5, "success"), &times)];
        }
        let engine = host.world.started();
        host.poll(&engine);
        let row = host.row(&engine, "state");
        assert_eq!(row["verdict"], json!(verdict), "{target} {metric}: {row}");
        let has_commit = host.messages().iter().any(|text| text.contains("commit"));
        let names_commit = verdict.is_some() && target["kind"] != "issue";
        assert_eq!(has_commit, names_commit, "{target} {metric}");
    }
}

#[test]
fn a_github_target_proves_its_commit_but_no_deployment_time() {
    let pull = json!({"kind": "pr", "number": PR});
    let run = json!({"kind": "check_run", "name": "nightly"});
    let ticket = json!({"kind": "issue", "number": TARGET});
    let commit = json!({"deployed_sha": HEAD});
    let other = json!({"deployed_sha": "f".repeat(40)});
    let live = json!({"deployed_before_start": EARLIER});
    for (target, metric, ready, verdict) in [
        (&pull, "state", &commit, Some("passed")),
        (&run, "conclusion", &commit, Some("passed")),
        (&run, "conclusion", &other, None),
        (&ticket, "state", &commit, None),
        (&run, "conclusion", &live, None),
    ] {
        let spec = json!({
            "probe": "github", "judge_mode": "never", "on_pass": "notify", "target": target,
            "on_fail": "notify_only", "ready_when": ready,
            "assertions": [{"metric": metric, "op": "ne", "value": "x"}],
        });
        let host = Host::with(&[schedule("state", spec)]);
        {
            let mut facts = host.world.facts();
            facts.open_pull();
            let times = json!({"started_at": OPENS, "completed_at": LATER, "head_sha": HEAD});
            facts.checks = vec![merge(check("nightly", 5, "success"), &times)];
        }
        let engine = host.world.started();
        host.poll(&engine);
        let row = host.row(&engine, "state");
        assert_eq!(row["verdict"], json!(verdict), "{target} {ready}: {row}");
    }
}

#[test]
fn the_judge_can_only_confirm_or_downgrade_a_passing_check() {
    let over = json!({"assertions": [{"metric": "p95_ms", "op": "lt", "value": 1}]});
    let none = json!({});
    let answer = |verdict: &str, reason: &str| json!({"verdict": verdict, "reason_code": reason});
    for (spec, answer, verdict, wakes) in [
        (&none, answer("pass", "consistent"), "passed", 1),
        (&none, answer("fail", "regression"), "failed", 1),
        (&none, answer("inconclusive", "unclear"), "inconclusive", 1),
        (&none, answer("pass", "regression"), "inconclusive", 1),
        (&none, json!({"verdict": "pass"}), "inconclusive", 1),
        (&over, answer("pass", "consistent"), "failed", 0),
    ] {
        let host = Host::with(&[judged("step", spec)]);
        let reply = answer.clone();
        host.world.answer(move |_| Ok(reply.clone()));
        let engine = host.world.started();
        host.poll(&engine);
        assert_eq!(host.row(&engine, "step")["verdict"], verdict, "{answer}");
        assert_eq!(host.world.wakes(), wakes, "{answer}");
    }
    let stale = Host::with(&[judged("step", &none)]);
    stale.world.facts().telemetry = Value::Null;
    let engine = stale.world.started();
    stale.poll(&engine);
    assert_eq!(stale.world.wakes(), 0);
}

#[test]
fn a_judged_reminder_waits_for_its_judge() {
    let terms = merge(reminder(), &json!({"judge_mode": "always"}));
    let host = Host::with(&[schedule("look", terms)]);
    host.world
        .answer(|_| Ok(json!({"verdict": "inconclusive", "reason_code": "unclear"})));
    let engine = host.world.started();
    host.world.rt.block_on(engine.set_draining(true)).unwrap();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "look")["state"], "pending");
    host.world.rt.block_on(engine.set_draining(false)).unwrap();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "look")["verdict"], "inconclusive");
    assert_eq!(host.world.wakes(), 1);
}

#[test]
fn check_judges_spend_their_own_and_the_daily_budget_but_no_issue_budget() {
    for (daily, check_daily) in [(20, 2), (2, 9)] {
        let mut host = Host::with(&["a", "b", "c"].map(|id| judged(id, &json!({}))));
        host.world.budgets["max_daily_wakes"] = json!(daily);
        host.world.checks["max_daily_check_wakes"] = json!(check_daily);
        let engine = host.world.started();
        for _ in 0..5 {
            host.poll(&engine);
        }
        assert_eq!(host.world.wakes(), 2);
        let report = inspected(&host.world, &engine);
        assert_eq!(report["checks"]["daily_check_wakes"]["used"], 2);
        assert_eq!(report["budgets"]["daily_wakes"]["used"], 2);
        let issues = report["budgets"]["issues"].as_array().unwrap();
        assert!(issues.iter().all(|issue| issue["wakes_used"] == 0));
        let exhausted = "foreman check_needs_founder\nreason daily_wakes_exhausted\nissue 2";
        assert_eq!(host.messages(), [exhausted]);

        let next_day = (NOW.div_euclid(DAY) + 1) * DAY;
        host.world.clock.set(next_day);
        let snapshot = json!({"sampled_at": "2027-01-15T23:59:00Z"});
        host.world.facts().telemetry = sample(&snapshot);
        host.poll(&engine);
        assert_eq!(host.world.wakes(), 3);
    }
}

#[test]
fn a_check_judge_that_may_still_run_blocks_every_judge() {
    let host = Host::with(&[judged("a", &json!({})), judged("b", &json!({}))]);
    host.world
        .answer(|_| Err(JudgeError::StillRunning("fixture".into())));
    let engine = host.world.started();
    for _ in 0..3 {
        host.poll(&engine);
    }
    assert_eq!(host.world.wakes(), 1);
    assert_eq!(host.world.alerts(), ["circuit_breaker"]);
    assert_eq!(host.row(&engine, "a")["state"], "pending");
    assert_eq!(host.row(&engine, "b")["state"], "pending");
}

#[test]
fn a_drain_starts_no_check_judge() {
    let host = Host::with(&[judged("a", &json!({})), schedule("b", reminder())]);
    let engine = host.world.started();
    host.world.rt.block_on(engine.set_draining(true)).unwrap();
    host.poll(&engine);
    assert_eq!(host.world.wakes(), 0);
    assert_eq!(host.row(&engine, "a")["state"], "pending");
    assert_eq!(host.row(&engine, "b")["state"], "completed");
}

#[test]
fn a_lost_summary_answer_repeats_neither_the_summary_nor_the_result() {
    for lost in [Outcome::LandsSilently, Outcome::Vanishes] {
        let host = Host::with(&[targeted("step")]);
        host.next_outcomes(&[Outcome::LandsSilently, lost]);
        let engine = host.world.started();
        host.poll(&engine);
        assert_eq!(host.deliveries(), ["anchor_only"]);
        host.poll(&engine);
        host.world.clock.advance(RETRY);
        host.poll(&engine);
        let engine = host.world.restart(engine);
        host.poll(&engine);
        assert_eq!(host.deliveries(), ["anchor_only", "target_only"]);
        let row = host.row(&engine, "step");
        assert_eq!(row["anchor_delivery_state"], "delivered");
        assert_eq!(row["target_delivery_state"], "uncertain");
        assert_eq!(
            host.messages(),
            [
                "foreman check_passed\nissue 7",
                "foreman check_needs_founder\nreason check_delivery_uncertain\nissue 7"
            ]
        );
    }
}

#[test]
fn a_refused_delivery_is_retried_later_unless_the_check_was_cancelled() {
    let host = Host::with(&[targeted("step"), targeted("next")]);
    host.next_outcomes(&[Outcome::Fails, Outcome::Fails]);
    let engine = host.world.started();
    host.poll(&engine);
    host.poll(&engine);
    assert_eq!(host.deliveries().len(), 2);
    host.post(&cancel("next"), LATER);
    host.world.clock.advance(RETRY);
    host.poll(&engine);
    assert_eq!(host.deliveries()[2..], ["anchor_only", "target_only"]);
    assert_eq!(host.row(&engine, "next")["state"], "cancelled");
    let step = host.row(&engine, "step");
    assert_eq!(step["target_delivery_state"], "delivered");
}

#[test]
fn an_anchor_result_is_repeated_only_after_a_scan_shows_that_it_is_missing() {
    let host = Host::with(&[schedule("step", telemetry(&json!({})))]);
    host.next_outcomes(&[Outcome::Vanishes]);
    let engine = host.world.started();
    host.poll(&engine);
    let state = |engine: &Engine| host.row(engine, "step")["anchor_delivery_state"].clone();
    assert_eq!(state(&engine), "uncertain");
    host.set_issue(ANCHOR, "state", json!("closed"));
    host.poll(&engine);
    assert_eq!(host.deliveries().len(), 1);
    host.set_issue(ANCHOR, "state", json!("open"));
    host.poll(&engine);
    assert_eq!(host.deliveries().len(), 2);
    assert_eq!(state(&engine), "delivered");
}

#[test]
fn a_delivery_that_a_crash_interrupted_is_reconciled_and_not_repeated() {
    let host = Host::with(&[targeted("step")]);
    let engine = host.world.started();
    host.poll(&engine);
    host.world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);
    let database = host.world.dir.path().join("coordinatord.db");
    let store = rusqlite::Connection::open(database).unwrap();
    let interrupted = "UPDATE scheduled_checks SET anchor_delivery_state = 'sending',
         anchor_comment_id = NULL, target_delivery_state = 'pending', target_comment_id = NULL";
    assert_eq!(store.execute(interrupted, ()).unwrap(), 1);
    drop(store);

    let engine = host.world.started();
    host.poll(&engine);
    let modes = ["anchor_only", "target_only", "target_only"];
    assert_eq!(host.deliveries(), modes);
    let row = host.row(&engine, "step");
    assert_eq!(row["anchor_delivery_state"], "delivered");
}

#[test]
fn a_target_that_cannot_take_a_comment_gets_none() {
    for (field, value) in [
        ("state", json!("closed")),
        ("locked", json!(true)),
        ("pull_request", json!({})),
    ] {
        let host = Host::with(&[targeted("step")]);
        host.set_issue(TARGET, field, value);
        let engine = host.world.started();
        host.poll(&engine);
        host.poll(&engine);
        assert_eq!(host.deliveries(), ["anchor_only"], "{field}");
        let row = host.row(&engine, "step");
        assert_eq!(row["target_delivery_state"], "failed", "{field}");
        let refused = "foreman check_needs_founder\nreason check_delivery_refused\nissue 7";
        assert_eq!(host.messages().last().unwrap(), refused, "{field}");
    }
}

#[test]
fn only_a_matching_result_of_the_foreman_app_completes_a_check() {
    let first = Host::with(&[targeted("step")]);
    let engine = first.world.started();
    first.poll(&engine);
    let comments = first.world.facts().comments.clone();
    let second = Host::signed_by(first.key);
    second.world.facts().comments = comments;
    let engine = second.world.started();
    second.poll(&engine);
    assert_eq!(second.row(&engine, "step")["verdict"], "passed");
    assert!(second.deliveries().is_empty() && second.messages().is_empty());
    assert!(second.world.facts().telemetry_reads.is_empty());

    let forged = Host::with(&[schedule("step", telemetry(&json!({})))]);
    forged.world.facts().telemetry = Value::Null;
    let result = json!({
        "version": 1, "repo": REPO, "issue": ANCHOR, "check_id": "step", "verdict": "passed",
        "schedule_digest": "0".repeat(64), "evaluated_at": LATER, "observed": {},
    });
    let body = render_result_marker(&result).unwrap();
    for app in [None, Some(FOREMAN_APP)] {
        let mut facts = forged.world.facts();
        facts.comment(ANCHOR, &body, app, LATER);
    }
    let engine = forged.world.started();
    forged.poll(&engine);
    assert_eq!(forged.row(&engine, "step")["state"], "pending");
}

#[test]
fn a_permanent_issue_is_never_admitted_as_work() {
    let host = Host::new();
    {
        let mut facts = host.world.facts();
        facts.batch = vec![1, ANCHOR];
        facts.candidates = vec![ANCHOR];
        facts.prerequisites = vec![1, ANCHOR];
        facts.issues.insert(1, issue(1, "Control", &[], "switch"));
    }
    let engine = host.world.started();
    host.poll(&engine);
    assert!(host.messages().is_empty());
    assert_eq!(host.world.facts().launches(), 0);

    host.set_issue(ANCHOR, "body", json!("backlog work"));
    host.poll(&engine);
    let outside = "foreman needs_decision\nreason outside_goal\nissue 2".to_owned();
    assert!(host.messages().contains(&outside));
}

#[test]
fn the_health_summarizes_the_checks() {
    let waits = json!({"not_before": CLOSES});
    let later = merge(schedule("later", reminder()), &waits);
    let host = Host::with(&[schedule("done", reminder()), later]);
    let engine = host.world.started();
    host.poll(&engine);
    let health = json!(host.world.rt.block_on(engine.health()).unwrap());
    assert_eq!(
        health["checks"],
        json!({
            "enabled": true, "anchor_suspended": false, "pending": 1, "completed": 1,
            "cancelled": 0, "last_poll_at": NOW, "last_full_scan_at": NOW,
            "check_wakes_today": 0, "uncertain_deliveries": 0, "filing_uncertain": 0,
        })
    );
}

const FILED: &str = "foreman check_failed_filed\nissue 90";
const FAILED: &str = "foreman check_needs_founder\nreason check_failed\nissue 2";

#[test]
fn a_bug_needs_both_permissions_and_a_second_failed_read() {
    let file = json!({"on_fail": "file_issue"});
    let notify = json!({"on_fail": "notify_only"});
    let judged = json!({"judge_mode": "always"});
    let over = over_budget();
    let good = sample(&json!({}));
    let text = sample(&json!({"metrics": {"p95_ms": "slow"}}));
    let old = json!({"sampled_at": "2027-01-13T07:59:00Z"});
    let stale = merge(over.clone(), &old);
    let filed = &["file_failure", "anchor_only"][..];
    let untyped = "foreman check_inconclusive\nissue 2";
    for (case, spec, reread, verdict, message) in [
        ("both", &file, &over, "failed", FILED),
        ("host off", &file, &over, "failed", FAILED),
        ("founder off", &notify, &over, "failed", FAILED),
        ("cleared", &file, &good, "passed", ""),
        ("cleared, to be judged", &judged, &good, "", ""),
        ("another type", &file, &text, "inconclusive", untyped),
        ("stale", &file, &stale, "", ""),
        ("unreadable", &file, &Value::Null, "", ""),
    ] {
        let allowed = case != "host off";
        let deliveries = match (verdict, message) {
            ("", _) => &[],
            (_, FILED) => filed,
            _ => &filed[1..],
        };
        let mut host = Host::allowing(&[filing("step", spec)]);
        host.world.checks["allow_issue_filing"] = json!(allowed);
        let engine = host.world.started();
        host.poll(&engine);
        let has_second_read = allowed && spec != &notify;
        let state = if has_second_read {
            "pending"
        } else {
            "completed"
        };
        assert_eq!(host.row(&engine, "step")["state"], state, "{case}");
        host.world.facts().telemetry = reread.clone();
        host.poll(&engine);
        let row = host.row(&engine, "step");
        assert_eq!(
            row["verdict"].as_str().unwrap_or(""),
            verdict,
            "{case}: {row}"
        );
        assert_eq!(host.deliveries(), deliveries, "{case}");
        assert_eq!(host.messages().join("|"), message, "{case}");
        assert_eq!(host.world.wakes(), 0, "{case}");

        if verdict.is_empty() {
            host.world.facts().telemetry = over.clone();
            host.poll(&engine);
            assert!(host.deliveries().is_empty(), "{case}");
            host.poll(&engine);
            assert_eq!(host.deliveries(), filed, "{case}");
        }
    }
}

#[test]
fn a_telemetry_failure_that_only_a_judge_sees_is_not_filed() {
    let host = Host::allowing(&[filing("step", &json!({"judge_mode": "always"}))]);
    host.world
        .answer(|_| Ok(json!({"verdict": "fail", "reason_code": "regression"})));
    host.world.facts().telemetry = sample(&json!({}));
    let engine = host.world.started();
    host.poll(&engine);
    assert_eq!(host.row(&engine, "step")["verdict"], "failed");
    assert_eq!(host.deliveries(), ["anchor_only"]);
    assert_eq!(host.messages(), [FAILED]);
}

#[test]
fn a_bug_is_requested_again_only_after_a_proven_refusal() {
    let filed = json!({"status": "filed", "issue": BUG});
    let linked = json!({"status": "linked", "issue": BUG});
    let failed = json!({"status": "failed", "reason": "fixture"});
    let absent = json!({"status": "uncertain", "reason": "fixture"});
    let lost = Value::Null;
    let refused = "foreman check_needs_founder\nreason check_filing_refused\nissue 2";
    let uncertain = "foreman check_needs_founder\nreason check_filing_uncertain\nissue 2";
    let reported = "foreman check_needs_founder\nreason check_failed\nissue 90";
    let held = "filing_uncertain";
    let (own, other, none) = ([Some(BUG), None], [None, Some(BUG)], [None, None]);
    for (answers, requests, searches, state, named, messages) in [
        (vec![&linked], 1, 0, "linked", other, &[reported][..]),
        (vec![&failed, &filed], 2, 0, "filed", own, &[refused, FILED]),
        (vec![&failed; 3], 3, 0, "failed", none, &[refused]),
        (vec![&lost, &filed], 1, 1, "filed", own, &[FILED]),
        (vec![&absent, &filed], 1, 1, "filed", own, &[FILED]),
        (vec![&lost, &absent], 1, 1, held, none, &[uncertain]),
        (vec![&lost, &failed, &filed], 1, 2, "filed", own, &[FILED]),
        (vec![&lost; 4], 1, 3, held, none, &[uncertain]),
    ] {
        let host = Host::allowing(&[filing("step", &json!({}))]);
        host.world.facts().filings = answers.iter().copied().cloned().collect();
        let engine = host.world.started();
        host.poll(&engine);
        for _ in 0..6 {
            host.poll(&engine);
            host.world.clock.advance(RETRY);
        }
        let sent = host.deliveries();
        let count = |mode: &str| sent.iter().filter(|sent| *sent == mode).count();
        let counts = (count("file_failure"), count("reconcile_failure"));
        assert_eq!(counts, (requests, searches), "{answers:?}");
        assert_eq!(count("anchor_only"), 1, "{answers:?}");
        assert_eq!(sent.last().unwrap(), "anchor_only", "{answers:?}");
        assert_eq!(host.named_issues(), named, "{answers:?}");
        assert_eq!(host.messages(), messages, "{answers:?}");
        let row = host.row(&engine, "step");
        assert_eq!(row["filing"], state, "{answers:?}");
        assert_eq!(
            [row["filed_issue"].as_u64(), row["linked_issue"].as_u64()],
            named
        );
        let health = json!(host.world.rt.block_on(engine.health()).unwrap());
        let held = u32::from(state == held);
        assert_eq!(health["checks"]["filing_uncertain"], held, "{answers:?}");
        assert_eq!(
            health["checks"]["uncertain_deliveries"], held,
            "{answers:?}"
        );
    }
}

#[test]
fn a_filing_that_a_crash_interrupted_is_only_looked_for() {
    let host = Host::allowing(&[filing("step", &json!({}))]);
    let engine = host.world.started();
    host.poll(&engine);
    host.poll(&engine);
    host.world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);
    let database = host.world.dir.path().join("coordinatord.db");
    let store = rusqlite::Connection::open(database).unwrap();
    store
        .execute_batch(
            "UPDATE check_filing_intents SET state = 'sending', issue = NULL;
             UPDATE scheduled_checks SET anchor_delivery_state = 'pending',
                 anchor_comment_id = NULL;",
        )
        .unwrap();
    drop(store);
    {
        let mut facts = host.world.facts();
        facts.calls.clear();
        facts.comments.get_mut(&ANCHOR).unwrap().truncate(1);
        facts.filings = [json!({"status": "filed", "issue": BUG})].into();
    }
    let engine = host.world.started();
    host.poll(&engine);
    assert_eq!(host.deliveries(), ["reconcile_failure", "anchor_only"]);
    assert_eq!(host.row(&engine, "step")["filed_issue"], BUG);
}

#[test]
fn a_refused_bug_is_dropped_once_the_check_or_its_authority_is_withdrawn() {
    for withdrawn in ["check", "permission", "key"] {
        let mut host = Host::allowing(&[filing("step", &json!({}))]);
        host.world.facts().filings = [json!({"status": "failed", "reason": "fixture"})].into();
        let engine = host.world.started();
        host.poll(&engine);
        host.poll(&engine);
        match withdrawn {
            "check" => {
                host.post(&cancel("step"), LATER);
            }
            "key" => host.world.checks["founder_public_key"] = json!(new_key().public_key()),
            _ => host.world.checks["allow_issue_filing"] = json!(false),
        }
        let engine = host.world.restart(engine);
        host.world.clock.advance(RETRY);
        host.poll(&engine);
        let is_released = withdrawn == "permission";
        let expected = &["file_failure", "anchor_only"][..1 + usize::from(is_released)];
        assert_eq!(host.deliveries(), expected, "{withdrawn}");
        let has_failed = host.messages().contains(&FAILED.to_owned());
        assert_eq!(has_failed, is_released, "{withdrawn}");
    }
}

#[test]
fn a_host_that_only_read_the_result_still_finds_the_check_by_its_bug() {
    let first = Host::allowing(&[filing("step", &json!({}))]);
    let engine = first.world.started();
    first.poll(&engine);
    first.poll(&engine);
    let comments = first.world.facts().comments.clone();
    let second = Host::signed_by(first.key);
    second.world.facts().comments = comments;
    let engine = second.world.started();
    second.poll(&engine);
    let report = second.world.rt.block_on(engine.inspect(Some(BUG))).unwrap();
    assert_eq!(report["checks"]["scheduled"][0]["filed_issue"], BUG);
}
