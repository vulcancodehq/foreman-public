//! Contract fixture, schema, and example verification suite.
//! Exercises all 68 `contract/fixtures/*.yml`, all 11 `contract/schema/*.json`,
//! all `contract/examples/*.json`, and every documented rule in `contract/CONTRACT.md`.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use foreman_contract::config::{explain_config_rows, parse_config};
use foreman_contract::lint::{RuleId, lint_snapshot};
use foreman_contract::schema::{
    SCHEMA_FILES, schema_document, validate_check_record, validate_check_result,
    validate_check_target_issue, validate_command_error, validate_command_result,
    validate_confirmation_result, validate_foreman_block, validate_measure_observation,
    validate_measure_observation_paths, validate_performance_decision, validate_snapshot,
    validate_watch_event, validate_watch_event_envelope,
};
use foreman_contract::snapshot::{
    BlockerRef, Issue, IssueState, parse_fixture_yaml, parse_snapshot_json,
};
use foreman_protocol::admin::FounderNoticeRecordResult;
use foreman_protocol::{RefineNextResult, RefineResult, RepoStateResult, WatchEvent};
use regex::Regex;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn contract_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract")
}

#[test]
fn lint_warns_about_each_retired_role_setting() {
    let fixture = parse_fixture_yaml(include_str!(
        "../../../../contract/fixtures/pair-settings.yml"
    ))
    .expect("parse fixture");
    let report = lint_snapshot(&fixture.snapshot, None);
    let warnings: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.rule.as_str() == "pair-role-key-ignored")
        .collect();
    assert_eq!(warnings.len(), 2);
    for key in ["implementer_effort", "reviewer_model"] {
        let warning = warnings
            .iter()
            .find(|f| f.message.contains(key))
            .expect(key);
        assert_eq!(warning.subject, "repo");
        assert_eq!(warning.severity.to_string(), "warning");
        assert!(warning.message.contains("foreman roles set"));
    }
}

#[test]
fn all_68_contract_fixtures_match_expected_findings_and_schema() {
    let fixtures_dir = contract_dir().join("fixtures");
    let mut files: Vec<PathBuf> = fs::read_dir(&fixtures_dir)
        .expect("read contract/fixtures")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension().and_then(|e| e.to_str()) == Some("yml")).then_some(path)
        })
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        68,
        "expected exactly 68 YAML fixtures in contract/fixtures"
    );

    let loaded: Vec<(String, String)> = files
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            let text = fs::read_to_string(path).expect("read fixture file");
            (name, text)
        })
        .collect();

    let start = Instant::now();
    let mut exercised: HashSet<RuleId> = HashSet::new();

    for (name, text) in &loaded {
        let fixture = parse_fixture_yaml(text)
            .unwrap_or_else(|e| panic!("failed to parse fixture {name}: {e}"));

        let snap_val = serde_json::to_value(&fixture.snapshot).expect("serialize snapshot");
        validate_snapshot(&snap_val)
            .unwrap_or_else(|e| panic!("fixture {name} snapshot violates schema: {e}"));

        let report = lint_snapshot(&fixture.snapshot, None);
        let payload = serde_json::to_value(report.to_cli_json()).expect("serialize lint payload");
        validate_command_result("lint", &payload)
            .unwrap_or_else(|e| panic!("fixture {name} lint payload violates schema: {e}"));
        for f in &report.findings {
            exercised.insert(f.rule);
            assert_eq!(
                f.severity,
                f.rule.severity(),
                "fixture {name}: severity mismatch for {}",
                f.rule
            );
        }

        let mut actual: Vec<String> = report
            .findings
            .iter()
            .map(|f| format!("{} {}", f.rule.as_str(), f.subject))
            .collect();
        actual.sort();

        let mut expected: Vec<String> = fixture
            .expect
            .iter()
            .map(|f| format!("{} {}", f.rule, f.subject))
            .collect();
        expected.sort();

        assert_eq!(
            actual,
            expected,
            "fixture {name} mismatch.\nActual detailed findings:\n{}",
            report
                .findings
                .iter()
                .map(|f| format!("  {} {}: {}", f.rule.as_str(), f.subject, f.message))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    let elapsed = start.elapsed();
    eprintln!(
        "68 contract fixtures parsed + schema-validated + linted in {:.2}ms",
        elapsed.as_secs_f64() * 1000.0
    );

    let unexercised: Vec<&str> = RuleId::ALL
        .iter()
        .filter(|(rule, _)| !exercised.contains(rule))
        .map(|(rule, _)| rule.as_str())
        .collect();
    assert!(
        unexercised.is_empty(),
        "rules not exercised by any fixture: {unexercised:?}"
    );
}

#[test]
fn lint_reports_ui_leaves_without_native_seed_ordering() {
    let fixture = parse_fixture_yaml(include_str!(
        "../../../../contract/fixtures/synthetic-seed-unordered.yml"
    ))
    .expect("parse fixture");
    fn native_blocker(number: u64) -> BlockerRef {
        BlockerRef {
            number,
            state: IssueState::Open,
            repo: None,
        }
    }
    type Case = (&'static str, u64, fn(&mut Issue), &'static [u64]);
    let cases: &[Case] = &[
        ("reversed and unordered", 5, |_| {}, &[4, 5]),
        (
            "local native blocker",
            5,
            |ui| ui.blocked_by.push(native_blocker(3)),
            &[4],
        ),
        (
            "same issue number in another repository",
            5,
            |ui| {
                ui.blocked_by.push(BlockerRef {
                    repo: Some("example/other".into()),
                    ..native_blocker(3)
                })
            },
            &[4, 5],
        ),
        (
            "path through an issue outside the Epic",
            2,
            |epic| {
                epic.sub_issues.retain(|child| child.number != 6);
            },
            &[4, 5, 7],
        ),
        (
            "incomplete Epic hierarchy",
            2,
            |epic| epic.hierarchy_complete = Some(false),
            &[],
        ),
        (
            "incomplete blocker evidence on an intermediary",
            6,
            |leaf| leaf.blockers_complete = Some(false),
            &[],
        ),
        (
            "closed seed leaf",
            2,
            |epic| {
                epic.sub_issues
                    .iter_mut()
                    .find(|child| child.number == 3)
                    .unwrap()
                    .state = IssueState::Closed;
            },
            &[],
        ),
        (
            "design leaf with a seed goal",
            3,
            |seed| {
                seed.body
                    .push_str("\n## Foreman\n```yaml\ndesign: {for: 4}\n```\n");
            },
            &[],
        ),
        (
            "design leaf with a UI path",
            5,
            |ui| {
                ui.body
                    .push_str("\n## Foreman\n```yaml\ndesign: {for: 4}\n```\n");
            },
            &[4],
        ),
        (
            "seed phrases in a fence or dated subsection",
            3,
            |seed| {
                seed.body = "## Goal\nKeep the demo data.\n\n```text\nsynthetic seed\n```\n\n### Decision, 2026-09-27\nInvestigate a synthetic fixture.\n".into();
            },
            &[],
        ),
    ];
    let issue_number = Regex::new(r"#(\d+)").unwrap();
    for &(name, number, edit, expected) in cases {
        let mut snapshot = fixture.snapshot.clone();
        edit(
            snapshot
                .issues
                .iter_mut()
                .find(|i| i.number == number)
                .unwrap(),
        );
        let report = lint_snapshot(&snapshot, None);
        let findings: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule.as_str() == "synthetic-seed-unordered")
            .collect();
        if expected.is_empty() {
            assert!(findings.is_empty(), "{name}: {findings:?}");
            continue;
        }
        assert_eq!(findings.len(), 1, "{name}: {findings:?}");
        assert_eq!(findings[0].subject, "#3", "{name}");
        assert_eq!(findings[0].severity.as_str(), "warning", "{name}");
        let named_ui_leaves: Vec<u64> = issue_number
            .captures_iter(&findings[0].message)
            .map(|capture| capture[1].parse().unwrap())
            .collect();
        assert_eq!(named_ui_leaves, expected, "{name}");
    }

    let config_with_docs_ui = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nvisual_qa:\n  scenario_dir: qa/scenarios\n  ui_paths:\n    - paths: [app/**/*.ts, docs/**]\n      recipes: [qa/browser#home]\n";
    for (citation, expected) in [
        ("docs/rfcs/task-history.md", &["#3"][..]),
        ("docs/history.md", &[][..]),
    ] {
        let mut snapshot = fixture.snapshot.clone();
        let seed = snapshot.issues.iter_mut().find(|i| i.number == 3).unwrap();
        seed.body.push_str(&format!("- Follow `{citation}`.\n"));
        let report = lint_snapshot(&snapshot, Some(config_with_docs_ui));
        let subjects: Vec<&str> = report
            .findings
            .iter()
            .filter(|f| f.rule.as_str() == "synthetic-seed-unordered")
            .map(|f| f.subject.as_str())
            .collect();
        assert_eq!(subjects, expected, "{citation}");
    }

    let config_without_qa =
        "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1";
    let report = lint_snapshot(&fixture.snapshot, Some(config_without_qa));
    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

#[test]
fn lint_validates_soft_doc_touch_paths_and_protected_overlap() {
    let fixture = parse_fixture_yaml(include_str!(
        "../../../../contract/fixtures/valid-soft-doc-touches.yml"
    ))
    .expect("parse fixture");
    let cases = [
        ("docs/commands.md", "contract/CONTRACT.md", true),
        ("*.md", "contract/CONTRACT.md", true),
        ("docs/**/*.md", "src/**", true),
        ("docs/**/*.md", "docs/**/*.rs", true),
        ("docs/setup.md#roles-file", "docs/generated/**", true),
        ("docs/guides/*.mdx", "docs/generated/**", true),
        ("docs/deep/overview.markdown", "src/**", true),
        ("src/lib.rs", "docs/**", false),
        ("src/index.ts#main", "docs/**", false),
        ("Cargo.toml", "docs/**", false),
        ("package.json", "docs/**", false),
        ("*", "src/**", false),
        ("**", "src/**", false),
        ("docs/**", "src/**", false),
        ("", "src/**", false),
        ("#only", "src/**", false),
        (".md", "src/**", false),
        ("docs/.md", "src/**", false),
        (".mdx", "src/**", false),
        ("docs/.mdx", "src/**", false),
        (".markdown", "src/**", false),
        ("docs/.markdown", "src/**", false),
        ("../foo.md", "src/**", false),
        ("docs/../foo.md", "src/**", false),
        ("/docs/foo.md", "src/**", false),
        (" docs/foo.md", "src/**", false),
        ("docs/foo.md ", "src/**", false),
        ("docs/foo.md #a", "src/**", false),
        ("docs/foo.md#sec#extra", "src/**", false),
        ("docs/foo.md# a ", "src/**", false),
        ("docs/foo.md#a b", "src/**", false),
        ("docs/setup.md#", "src/**", false),
        ("docs/setup.md#roles-file", "docs/setup.md", false),
        ("docs/commands.md", "docs/**", false),
        ("docs/**/*.md", "docs/commands.md", false),
        ("docs/**/*.md", "docs/guides/**", false),
    ];
    for (selector, hotspot, valid) in cases {
        let config = format!(
            "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nlanes:\n  soft_doc_touches: {}\nhotspots: {}\n",
            json!([selector]),
            json!([hotspot]),
        );
        let report = lint_snapshot(&fixture.snapshot, Some(&config));
        assert_eq!(report.has_errors(), !valid, "{selector:?}: {report:?}");
        if !valid {
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == RuleId::ConfigInvalid)
            );
        }
    }

    let serial = r#"contract: 2
areas: [app]
merge:
  required_checks: [check]
control_issue: 1
lanes:
  soft_doc_touches: ['docs/migrations/*.md']
serial_resources:
  - name: migrations
    paths: ['docs/migrations/**']
"#;
    let report = lint_snapshot(&fixture.snapshot, Some(serial));
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.rule == RuleId::ConfigInvalid)
    );
}

#[test]
fn observations_issue_accepts_only_a_positive_integer_other_than_the_control_issue() {
    let fixture = parse_fixture_yaml(
        "description: control only\nsnapshot:\n  issues:\n    - number: 1\n      title: Control\n",
    )
    .unwrap();
    for (extra, valid) in [
        ("", true),
        ("observations_issue: 2", true),
        ("observations_issue: 1", false),
        ("observations_issue: 0", false),
        ("observations_issue: -2", false),
        ("observations_issue: 2.5", false),
        ("observations_issue: '2'", false),
        ("observations_issue: null", false),
        ("observations_isue: 2", false),
    ] {
        let config = format!(
            "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\n{extra}"
        );
        let report = lint_snapshot(&fixture.snapshot, Some(&config));
        let invalid = report
            .findings
            .iter()
            .any(|f| f.rule == RuleId::ConfigInvalid);
        assert_eq!(invalid, !valid, "{extra:?}: {:?}", report.findings);
    }
}

#[test]
fn check_records_accept_only_the_closed_v1_vocabulary() {
    let schedule = json!({
        "version": 1, "op": "schedule", "repo": "acme/app", "issue": 2, "check_id": "slow-step.1",
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "target_issue": 7, "summary": "Watch p95 after the index change",
        "refs": {"pr": 5, "issue": 4, "commit": "abc1234", "doc": "docs/rfcs/a-1.v2.md"},
        "spec": {
            "probe": "reminder", "judge_mode": "never",
            "on_pass": "record_only", "on_fail": "notify_only"
        }
    });
    let cancel = json!({
        "version": 1, "op": "cancel", "repo": "acme/app", "issue": 2, "check_id": "slow-step.1"
    });
    let result = json!({
        "version": 1, "repo": "acme/app", "issue": 2, "check_id": "slow-step.1",
        "schedule_digest": "a".repeat(64), "verdict": "passed",
        "evaluated_at": "2027-01-11T00:00:00Z",
        "observed": {"p95_ms": 41.5, "fresh": true, "conclusion": "timed_out"},
        "sample": {
            "sampled_at": "2027-01-11T00:00:00Z", "started_at": "2027-01-10T22:00:00Z",
            "finish_at": "2027-01-10T23:00:00Z", "data_day": "2027-01-10", "run_id": 91,
            "deployed_sha": "abc1234", "deployed_at": "2027-01-10T21:00:00Z"
        },
        "filed_issue": 9, "linked_issue": 8
    });
    type Validate = fn(&Value) -> Result<(), String>;
    const CHECK: Validate = validate_check_record;
    const RESULT: Validate = validate_check_result;
    for (validate, record, optional) in [
        (CHECK, &schedule, &["target_issue", "summary", "refs"][..]),
        (CHECK, &cancel, &[]),
        (RESULT, &result, &["sample", "filed_issue", "linked_issue"]),
    ] {
        validate(record).unwrap();
        for key in record.as_object().unwrap().keys() {
            let mut edited = record.clone();
            edited.as_object_mut().unwrap().remove(key);
            let is_optional = optional.contains(&key.as_str());
            assert_eq!(validate(&edited).is_ok(), is_optional, "without {key}");
            if is_optional {
                edited[key] = json!(0);
                assert!(validate(&edited).is_err(), "{key}: 0");
            }
        }
    }

    for (key, accepted) in [
        ("probe", &["reminder"][..]),
        ("judge_mode", &["never", "always"]),
        ("on_pass", &["record_only", "notify", "comment_issue"]),
        ("on_fail", &["notify_only", "file_issue"]),
    ] {
        let mut edited = schedule.clone();
        for value in accepted {
            edited["spec"][key] = json!(value);
            CHECK(&edited).unwrap();
        }
        for value in ["comment_and_close", "shell", ""] {
            edited["spec"][key] = json!(value);
            assert!(CHECK(&edited).is_err(), "{key}: {value}");
        }
        edited["spec"].as_object_mut().unwrap().remove(key);
        assert!(CHECK(&edited).is_err(), "without {key}");
    }

    for (validate, record, key, value) in [
        (CHECK, &schedule, "version", json!(2)),
        (CHECK, &schedule, "op", json!("close")),
        (CHECK, &schedule, "repo", json!("acme")),
        (CHECK, &schedule, "issue", json!(0)),
        (CHECK, &schedule, "check_id", json!("a --> b")),
        (CHECK, &schedule, "deadline", json!("soon")),
        (CHECK, &schedule, "note", json!("prose")),
        (CHECK, &cancel, "deadline", json!("2027-01-12T00:00:00Z")),
        (CHECK, &cancel, "summary", json!("why")),
        (CHECK, &cancel, "refs", json!({"pr": 5})),
        (RESULT, &result, "verdict", json!("maybe")),
        (RESULT, &result, "schedule_digest", json!("abc")),
        (
            RESULT,
            &result,
            "observed",
            json!({"summary": "looks fine"}),
        ),
        (RESULT, &result, "notes", json!("prose")),
    ] {
        let mut edited = record.clone();
        edited[key] = value;
        assert!(validate(&edited).is_err(), "{edited}");
    }
}

#[test]
fn check_context_and_evidence_fields_are_bounded() {
    let schedule = json!({
        "version": 1, "op": "schedule", "repo": "acme/app", "issue": 2, "check_id": "c",
        "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z",
        "spec": {
            "probe": "reminder", "judge_mode": "never",
            "on_pass": "record_only", "on_fail": "notify_only"
        }
    });
    let result = json!({
        "version": 1, "repo": "acme/app", "issue": 2, "check_id": "c",
        "schedule_digest": "a".repeat(64), "verdict": "passed",
        "evaluated_at": "2027-01-11T00:00:00Z", "observed": {}
    });
    let accepts = |field: &str, value: &Value| {
        let is_record = matches!(field, "summary" | "refs");
        let mut edited = if is_record { &schedule } else { &result }.clone();
        edited[field] = value.clone();
        if is_record {
            validate_check_record(&edited).is_ok()
        } else {
            validate_check_result(&edited).is_ok()
        }
    };

    for (summary, valid) in [
        ("é".repeat(240), true),
        ("a <b> -- c".into(), true),
        (String::new(), false),
        ("é".repeat(241), false),
        ("two\nlines".into(), false),
        ("tab\there".into(), false),
        ("bell\u{7}".into(), false),
        ("next\u{85}line".into(), false),
        ("open <!-- x".into(), false),
        ("close --> x".into(), false),
    ] {
        assert_eq!(accepts("summary", &json!(summary)), valid, "{summary:?}");
    }

    for (refs, valid) in [
        (json!({"pr": 1}), true),
        (json!({"issue": 1}), true),
        (json!({"commit": "a".repeat(40)}), true),
        (json!({}), false),
        (json!({"pr": 0}), false),
        (json!({"issue": "1"}), false),
        (json!({"commit": "main"}), false),
        (json!({"url": "https://example.com"}), false),
    ] {
        assert_eq!(accepts("refs", &refs), valid, "{refs}");
    }

    for (doc, valid) in [
        ("README.md".to_owned(), true),
        ("docs/.hidden/a..b.md".to_owned(), true),
        (format!("{}.md", "a".repeat(197)), true),
        (format!("{}.md", "a".repeat(198)), false),
        (".md".to_owned(), false),
        ("/docs/a.md".to_owned(), false),
        ("docs//a.md".to_owned(), false),
        ("./a.md".to_owned(), false),
        ("docs/./a.md".to_owned(), false),
        ("../a.md".to_owned(), false),
        ("docs/../a.md".to_owned(), false),
        ("docs/a b.md".to_owned(), false),
        ("docs/a.txt".to_owned(), false),
    ] {
        assert_eq!(accepts("refs", &json!({"doc": doc})), valid, "{doc:?}");
    }

    for (observed, valid) in [
        (json!("success"), true),
        (json!("v1.2_rc-3"), true),
        (json!("a".repeat(64)), true),
        (json!("a".repeat(65)), false),
        (json!(""), false),
        (json!("Success"), false),
        (json!("looks fine"), false),
        (json!("https://example.com"), false),
        (json!("a..b"), false),
        (json!("-a"), false),
        (json!("a\n"), false),
        (json!(null), false),
        (json!(["a"]), false),
    ] {
        let metric = json!({"conclusion": observed});
        assert_eq!(accepts("observed", &metric), valid, "{metric}");
    }

    assert!(accepts(
        "sample",
        &json!({"sampled_at": "2027-01-11T00:00:00Z"})
    ));
    assert!(!accepts("sample", &json!({"run_id": 1})));
    for (key, value, valid) in [
        ("data_day", json!("2028-02-29"), true),
        ("data_day", json!("2027-02-29"), false),
        ("data_day", json!("2027-13-01"), false),
        ("data_day", json!("2027-1-1"), false),
        ("run_id", json!(0), false),
        ("run_id", json!("1"), false),
        ("deployed_sha", json!("ABC1234"), false),
        ("sampled_at", json!("yesterday"), false),
        ("started_at", json!("yesterday"), false),
        ("finish_at", json!("yesterday"), false),
        ("deployed_at", json!("yesterday"), false),
        ("note", json!("prose"), false),
    ] {
        let mut sample = json!({"sampled_at": "2027-01-11T00:00:00Z"});
        sample[key] = value;
        assert_eq!(accepts("sample", &sample), valid, "{sample}");
    }
}

#[test]
fn check_specs_accept_only_the_typed_inputs_of_their_probe() {
    let accepts = |spec: &Value| {
        let record = json!({
            "version": 1, "op": "schedule", "repo": "acme/app", "issue": 2, "check_id": "c",
            "not_before": "2027-01-10T00:00:00Z", "deadline": "2027-01-12T00:00:00Z", "spec": spec
        });
        validate_check_record(&record).is_ok()
    };
    let with = |spec: &Value, edits: Value| {
        let mut edited = spec.clone();
        let object = edited.as_object_mut().unwrap();
        for (key, value) in edits.as_object().unwrap() {
            if value.is_null() {
                object.remove(key);
            } else {
                object.insert(key.clone(), value.clone());
            }
        }
        edited
    };
    let pr = json!({"kind": "pr", "number": 7});
    let assertion = json!({"metric": "p95_ms", "op": "lte", "value": 50});
    let reminder = json!({
        "probe": "reminder", "judge_mode": "never", "on_pass": "notify", "on_fail": "notify_only"
    });
    let github = with(
        &reminder,
        json!({"probe": "github", "target": pr, "assertions": [assertion]}),
    );
    let telemetry = with(
        &reminder,
        json!({"probe": "telemetry", "view": "step.latency", "assertions": [assertion]}),
    );
    let sha = "a".repeat(40);

    for (spec, edits, valid) in [
        (&reminder, json!({}), true),
        (&reminder, json!({"failure_key": "slow-step"}), true),
        (&reminder, json!({"failure_key": "Slow step"}), false),
        (&reminder, json!({"assertions": [assertion]}), false),
        (
            &reminder,
            json!({"ready_when": {"data_day": "2027-01-10"}}),
            false,
        ),
        (&github, json!({}), true),
        (&github, json!({"failure_key": "slow-step"}), true),
        (&github, json!({"target": null}), false),
        (&github, json!({"assertions": null}), false),
        (&github, json!({"view": "step.latency"}), false),
        (&telemetry, json!({}), true),
        (&telemetry, json!({"failure_key": "slow-step"}), true),
        (&telemetry, json!({"view": null}), false),
        (&telemetry, json!({"view": "sum(rate(x))"}), false),
        (&telemetry, json!({"assertions": null}), false),
        (&telemetry, json!({"target": pr}), false),
    ] {
        let edited = with(spec, edits);
        assert_eq!(accepts(&edited), valid, "{edited}");
    }

    let mut edits: Vec<(Value, bool)> = [
        (json!({"kind": "issue", "number": 7}), true),
        (json!({"kind": "check_run", "name": "CI / check"}), true),
        (
            json!({"kind": "check_run", "name": "check", "ref": "main"}),
            true,
        ),
        (json!({"kind": "commit", "sha": sha}), true),
        (json!({"kind": "pr", "number": 0}), false),
        (json!({"kind": "pr", "number": 7, "sha": sha}), false),
        (json!({"kind": "issue"}), false),
        (json!({"kind": "check_run", "name": ""}), false),
        (
            json!({"kind": "check_run", "name": "check", "ref": ""}),
            false,
        ),
        (json!({"kind": "commit", "sha": "main"}), false),
        (json!({"kind": "release", "number": 7}), false),
    ]
    .map(|(target, valid)| (json!({"target": target}), valid))
    .into();
    edits.extend(
        [
            (json!({"min_finish_at": "2027-01-10T00:00:00Z"}), true),
            (json!({"data_day": "2027-01-10"}), true),
            (json!({"deployed_sha": sha}), true),
            (
                json!({"deployed_before_start": "2027-01-10T00:00:00Z"}),
                true,
            ),
            (json!({"max_sample_age_secs": 60}), true),
            (json!({}), false),
            (json!({"min_finish_at": "soon"}), false),
            (json!({"data_day": "10 January"}), false),
            (json!({"deployed_sha": "main"}), false),
            (json!({"deployed_before_start": "soon"}), false),
            (json!({"max_sample_age_secs": 0}), false),
            (json!({"shell": "true"}), false),
        ]
        .map(|(ready_when, valid)| (json!({"ready_when": ready_when}), valid)),
    );
    edits.extend(
        [
            (json!(vec![&assertion; 32]), true),
            (json!(vec![&assertion; 33]), false),
            (json!([]), false),
            (json!([{"metric": "P95 ms", "op": "eq", "value": 1}]), false),
            (
                json!([{"metric": "a", "op": "eq", "value": 1, "note": "x"}]),
                false,
            ),
            (json!([{"metric": "a", "op": "eq"}]), false),
        ]
        .map(|(assertions, valid)| (json!({"assertions": assertions}), valid)),
    );
    for (op, number, scalar) in [
        ("eq", true, true),
        ("ne", true, true),
        ("lt", true, false),
        ("lte", true, false),
        ("gt", true, false),
        ("gte", true, false),
        ("matches", false, false),
    ] {
        for (value, valid) in [
            (json!(1.5), number),
            (json!(true), scalar),
            (json!("success"), scalar),
            (json!(""), false),
            (json!("x".repeat(101)), false),
            (json!([1]), false),
        ] {
            let assertions = json!([{"metric": "state", "op": op, "value": value}]);
            edits.push((json!({"assertions": assertions}), valid));
        }
    }
    for (edit, valid) in edits {
        let edited = with(&github, edit.clone());
        assert_eq!(accepts(&edited), valid, "{edited}");
        if edit.get("target").is_none() {
            let edited = with(&telemetry, edit);
            assert_eq!(accepts(&edited), valid, "{edited}");
        }
    }
}

#[test]
fn check_targets_exclude_the_control_and_observations_issues() {
    let text = "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\ncontrol_issue: 1\nobservations_issue: 2\n";
    let config = parse_config(text).unwrap();
    for (target, valid) in [
        (None, true),
        (Some(json!(7)), true),
        (Some(json!(1)), false),
        (Some(json!(2)), false),
        (Some(json!(2.0)), false),
        (Some(Value::Null), false),
    ] {
        let mut record = json!({"op": "schedule"});
        if let Some(target) = target {
            record["target_issue"] = target;
        }
        let checked = validate_check_target_issue(&record, &config);
        assert_eq!(checked.is_ok(), valid, "{record}: {checked:?}");
    }

    let rows = explain_config_rows(&config, Some(text), "repo");
    let row = rows.iter().find(|row| row.key == "observations_issue");
    assert_eq!(row.map(|row| &row.value), Some(&json!(2)));
}

#[test]
fn every_rule_is_documented_in_contract_md_with_matching_severity() {
    let contract_md =
        fs::read_to_string(contract_dir().join("CONTRACT.md")).expect("read contract/CONTRACT.md");
    assert_eq!(RuleId::ALL.len(), 71);
    for &(rule, severity) in RuleId::ALL {
        let pat = format!(
            r"\| `{}` +\| {} +\|",
            regex::escape(rule.as_str()),
            severity.as_str()
        );
        let re = Regex::new(&pat).expect("valid regex");
        assert!(
            re.is_match(&contract_md),
            "rule {} ({}) not documented in contract/CONTRACT.md",
            rule.as_str(),
            severity.as_str()
        );
    }
}

#[test]
fn finding_rule_schema_matches_lint_rule_ids() {
    let schema = schema_document("command-results").expect("parse command-results schema");
    let mut schema_rules: Vec<&str> = schema
        .pointer("/$defs/Finding/properties/rule/enum")
        .and_then(Value::as_array)
        .expect("Finding.rule enum")
        .iter()
        .map(|value| value.as_str().expect("string Finding.rule enum entry"))
        .collect();
    let mut lint_rules: Vec<&str> = RuleId::ALL.iter().map(|(rule, _)| rule.as_str()).collect();
    schema_rules.sort_unstable();
    lint_rules.sort_unstable();
    assert_eq!(
        schema_rules, lint_rules,
        "Finding.rule enum must match RuleId"
    );
}

#[test]
fn contract_examples_validate_against_embedded_schemas() {
    assert_eq!(SCHEMA_FILES.len(), 11);
    jsonschema::meta::validate(&schema_document("command-results").unwrap()).unwrap();

    let examples_dir = contract_dir().join("examples");
    let read_json = |file: &str| -> Value {
        let text = fs::read_to_string(examples_dir.join(file))
            .unwrap_or_else(|e| panic!("read example {file}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse example {file}: {e}"))
    };

    assert!(
        validate_confirmation_result(&read_json("confirmation-result-valid.json")).is_ok(),
        "confirmation-result-valid.json should pass"
    );
    assert!(
        validate_confirmation_result(&read_json("confirmation-result-invalid.json")).is_err(),
        "confirmation-result-invalid.json should fail"
    );

    assert!(
        validate_measure_observation(&read_json("measure-observation-valid.json")).is_ok(),
        "measure-observation-valid.json should pass"
    );
    assert!(
        validate_measure_observation(&read_json("measure-observation-invalid.json")).is_err(),
        "measure-observation-invalid.json should fail"
    );
    let mut observation = read_json("measure-observation-valid.json");
    assert_eq!(validate_measure_observation_paths(&observation), Ok(()));
    observation["private"]["a/b~c"] = Value::Null;
    observation["public"]["attempts"] = serde_json::json!([
        {"n": 1, "warmup": false, "outcome": "ok", "lower_bound_ms": 4},
        {"n": 2, "warmup": false, "outcome": "skipped", "elapsed_ms": -1, "lower_bound_ms": 4},
        {"n": 3, "warmup": false, "outcome": "timeout", "elapsed_ms": 9}
    ]);
    assert_eq!(
        validate_measure_observation_paths(&observation).unwrap_err(),
        [
            "/private/a~1b~0c",
            "/public/attempts/0/elapsed_ms",
            "/public/attempts/0/lower_bound_ms",
            "/public/attempts/1/elapsed_ms",
            "/public/attempts/1/lower_bound_ms",
            "/public/attempts/2/elapsed_ms",
            "/public/attempts/2/lower_bound_ms",
        ]
    );
    assert_eq!(
        validate_measure_observation_paths(&Value::Null).unwrap_err(),
        [""]
    );

    assert!(
        validate_performance_decision(&read_json("performance-decision-valid.json")).is_ok(),
        "performance-decision-valid.json should pass"
    );
    assert!(
        validate_performance_decision(&read_json("performance-decision-invalid.json")).is_err(),
        "performance-decision-invalid.json should fail"
    );

    let snapshot_text =
        fs::read_to_string(examples_dir.join("snapshot.json")).expect("read snapshot.json");
    let snapshot = parse_snapshot_json(&snapshot_text).expect("valid example snapshot.json");
    let report = lint_snapshot(&snapshot, None);
    assert!(
        report.findings.is_empty(),
        "example snapshot.json should lint cleanly, got: {:?}",
        report.findings
    );

    let outputs = read_json("output-formats.json");
    for (idx, event) in outputs["events"]
        .as_array()
        .expect("events array")
        .iter()
        .enumerate()
    {
        validate_watch_event(event)
            .unwrap_or_else(|e| panic!("output-formats.json events[{idx}] failed: {e}"));
        let mut extra = event.clone();
        extra["unknown"] = true.into();
        assert!(
            validate_watch_event(&extra).is_err(),
            "events[{idx}] accepts an unknown field"
        );
        let mut missing = event.clone();
        missing.as_object_mut().unwrap().remove("ts_unix");
        assert!(
            validate_watch_event(&missing).is_err(),
            "events[{idx}] accepts a missing timestamp"
        );
        let mut envelope = serde_json::json!({
            "seq": idx + 1,
            "repo": event["repo"].as_str().unwrap_or("_global"),
            "event": event,
        });
        validate_watch_event_envelope(&envelope).unwrap();
        envelope["created_at"] = "2026-01-01T00:00:00Z".into();
        assert!(validate_watch_event_envelope(&envelope).is_err());
    }
    validate_command_error(&outputs["error"]).expect("output-formats.json error valid");
    for error in outputs["error_variants"]
        .as_array()
        .expect("error_variants array")
    {
        validate_command_error(error)
            .unwrap_or_else(|e| panic!("output-formats.json error variant {error} failed: {e}"));
    }
    for (error, valid) in [
        (json!({"error": "failed", "exit": 2}), true),
        (
            json!({"error": "failed", "exit": 2, "code": "rate_limited"}),
            true,
        ),
        (
            json!({"error": "failed", "exit": 1, "code": "conflict"}),
            true,
        ),
        (
            json!({"error": "failed", "exit": 1, "code": "origin_mismatch"}),
            true,
        ),
        (json!({"error": "failed", "exit": 1}), true),
        (json!({"error": "failed", "exit": 0}), false),
        (json!({"error": "failed", "exit": 3}), false),
        (json!({"error": "failed", "exit": "2"}), false),
        (json!({"error": "failed"}), false),
        (json!({"error": "failed", "exit": 2, "code": ""}), false),
        (json!({"error": "failed", "exit": 2, "code": null}), false),
        (json!({"error": "failed", "exit": 2, "code": 7}), false),
        (json!({"error": "failed", "exit": 2, "extra": true}), false),
        (
            json!({
                "error": "failed",
                "exit": 2,
                "deferred": {
                    "reason": "github-budget",
                    "credential": "operator",
                    "bucket": "core",
                    "remaining": 20,
                    "limit": 100,
                    "percent": 20,
                    "retry_at": "2026-10-20T13:00:00Z"
                }
            }),
            false,
        ),
    ] {
        let result = validate_command_error(&error);
        assert_eq!(result.is_ok(), valid, "{error}: {result:?}");
    }
    for (idx, mode) in outputs["alert_modes"]
        .as_array()
        .expect("alert_modes array")
        .iter()
        .enumerate()
    {
        validate_command_result("alert", mode)
            .unwrap_or_else(|e| panic!("output-formats.json alert_modes[{idx}] failed: {e}"));
    }
    for (cmd_name, payload) in outputs["commands"].as_object().expect("commands object") {
        validate_command_result(cmd_name, payload)
            .unwrap_or_else(|e| panic!("output-formats.json commands.{cmd_name} failed: {e}"));
    }
}

#[test]
fn lane_exited_accepts_only_the_outcomes_that_foremand_emits() {
    let validate = |outcome: &str| {
        validate_watch_event(&json!({
            "type": "lane_exited", "repo": "acme/app", "issue": 4,
            "attempt_id": "11111111-2222-4333-8444-555555555555",
            "exit": {"outcome": "exited", "code": 0}, "outcome": outcome, "ts_unix": 1,
        }))
    };
    for outcome in [
        "completed",
        "exited_with_pr",
        "failed",
        "hand_back",
        "ask_user",
        "not_actionable",
        "killed",
        "stopped",
        "signaled",
    ] {
        validate(outcome).unwrap();
    }
    for outcome in ["in_review_armed", "merged", "not_logged_in", ""] {
        assert!(validate(outcome).is_err(), "{outcome:?}");
    }
}

fn protocol_json<T: DeserializeOwned + Serialize>(value: Value) -> Value {
    serde_json::to_value(serde_json::from_value::<T>(value).unwrap()).unwrap()
}

#[test]
fn check_events_round_trip_typed_gates_and_legacy_payloads() {
    for kind in ["check_failed", "checks_passed"] {
        let mut event = json!({
            "type": kind, "repo": "acme/app", "pr_number": 7, "head_sha": "abc", "ts_unix": 1,
        });
        if kind == "check_failed" {
            event["check_name"] = json!("Visual QA");
        }
        validate_watch_event(&event).unwrap();
        assert_eq!(protocol_json::<WatchEvent>(event.clone()), event);

        for state in [
            "passed",
            "pending",
            "failed",
            "changes_requested",
            "waived",
            "blocked",
        ] {
            event["gates"] = json!([{
                "gate_id": "visual_qa", "check_name": "Visual QA", "head_sha": "abc",
                "state": state, "lacks": ["qa_receipt"], "artifacts_url": null,
            }]);
            validate_watch_event(&event).unwrap();
            assert_eq!(protocol_json::<WatchEvent>(event.clone()), event);
        }

        event["gates"][0]["state"] = json!("unknown");
        assert!(validate_watch_event(&event).is_err());
        assert!(serde_json::from_value::<WatchEvent>(event).is_err());
    }
}

#[test]
fn v2_protocol_results_match_the_command_schema() {
    let refine_outcome = |action| {
        protocol_json::<RefineResult>(json!({
            "dry_run": false, "issue": 1, "action": action, "base": "a".repeat(40),
            "revision_before": "b".repeat(64), "revision_after": "c".repeat(64)
        }))
    };
    for (command, result) in [
        (
            "refine",
            protocol_json::<RefineNextResult>(json!({
                "repo": "acme/app", "count": 1, "candidates": [1], "complete": false,
                "next": [{"issue": 1, "disposition": "redraft", "draft_path": "draft.md"}]
            })),
        ),
        ("refine", refine_outcome("partial")),
        ("refine", refine_outcome("failed")),
        (
            "state",
            protocol_json::<RepoStateResult>(json!({
                "repo": "acme/app", "today": "2026-01-01", "has_invalid": true,
                "issues": [{"number": 1, "title": "Work", "state": "invalid", "design_product": 2}],
                "rendered": "Work: invalid"
            })),
        ),
        (
            "founder-notice",
            protocol_json::<FounderNoticeRecordResult>(json!({
                "repo": "acme/app", "dry_run": false, "action": "refused", "reason": "Scope",
                "authority": {
                    "repo": "acme/app", "action": "recovery-followup", "decision": "refuse",
                    "reasons": [{"reason": "outside-subject", "grant": "narrow"}],
                    "policy_revision": 1, "decision_id": "refused-1"
                }
            })),
        ),
    ] {
        validate_command_result(command, &result)
            .unwrap_or_else(|error| panic!("{command} rejected {result}: {error}"));
    }
}

#[test]
fn foreman_block_accepts_only_lowercase_sha256_spec_hashes() {
    let mut block = serde_json::json!({
        "lane": {
            "base": "ac39c32",
            "refreshed_at": "2026-09-27T10:12:00Z",
            "touches": []
        }
    });
    assert!(validate_foreman_block(&block).is_ok());
    for (hash, valid) in [
        ("abc01234".repeat(8), true),
        ("a".repeat(63), false),
        ("a".repeat(65), false),
        ("A".repeat(64), false),
        ("g".repeat(64), false),
    ] {
        block["lane"]["spec_hash"] = hash.clone().into();
        assert_eq!(validate_foreman_block(&block).is_ok(), valid, "{hash}");
    }
}

#[test]
fn milestone_pattern_supports_js_lookahead_and_rejects_invalid_regex() {
    let fixture = r#"description: milestone lookahead pattern
config: |
  contract: 2
  areas: [app]
  control_issue: 1
  merge:
    required_checks: [check]
  milestones:
    pattern: "^(?!M0$)M[0-9]+$"
snapshot:
  milestones:
    - number: 1
      title: M1
      state: OPEN
    - number: 2
      title: M0
      state: OPEN
    - number: 3
      title: Backlog
      state: OPEN
  issues:
    - number: 1
      title: Control
"#;
    let parsed = parse_fixture_yaml(fixture).expect("parse fixture");
    let report = lint_snapshot(&parsed.snapshot, None);
    let unordered: Vec<&str> = report
        .findings
        .iter()
        .filter(|f| f.rule == RuleId::MilestoneUnordered)
        .map(|f| f.message.as_str())
        .collect();
    assert_eq!(unordered.len(), 2, "got findings: {:?}", report.findings);
    assert!(unordered.iter().any(|m| m.contains("\"M0\"")));
    assert!(unordered.iter().any(|m| m.contains("\"Backlog\"")));
    assert!(!unordered.iter().any(|m| m.contains("\"M1\"")));

    let bad_fixture = r#"description: invalid milestone regex
config: |
  contract: 2
  areas: [app]
  control_issue: 1
  merge:
    required_checks: [check]
  milestones:
    pattern: "[unclosed"
snapshot:
  issues:
    - number: 1
      title: Control
"#;
    let bad = parse_fixture_yaml(bad_fixture).expect("parse fixture");
    let bad_report = lint_snapshot(&bad.snapshot, None);
    assert!(
        bad_report
            .findings
            .iter()
            .any(|f| f.rule == RuleId::ConfigInvalid),
        "expected config-invalid for invalid milestones.pattern, got: {:?}",
        bad_report.findings
    );
}

#[test]
fn pair_config_schema_matches_model_catalogue_and_effort_matrix() {
    use foreman_host_config::models::{ALL_EFFORTS, MODEL_CATALOGUE};
    use foreman_protocol::HarnessKind;

    let pair_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/pair");
    let cfg_schema: Value = serde_json::from_str(
        &fs::read_to_string(pair_dir.join("config.schema.json")).expect("read config.schema.json"),
    )
    .expect("parse config.schema.json");
    let validator = jsonschema::options()
        .build(&cfg_schema)
        .expect("compile packages/pair/config.schema.json");

    let enum_ids = |prop: &str| -> Vec<String> {
        cfg_schema["properties"][prop]["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("missing enum for {prop}"))
            .iter()
            .map(|v| v.as_str().expect("string enum entry").to_owned())
            .collect()
    };

    let all_ids: Vec<String> = MODEL_CATALOGUE.iter().map(|m| m.id.to_owned()).collect();
    let designer_ids: Vec<String> = MODEL_CATALOGUE
        .iter()
        .filter(|m| m.designer_allowed)
        .map(|m| m.id.to_owned())
        .collect();
    assert_eq!(enum_ids("reviewer_model"), all_ids);
    assert_eq!(enum_ids("implementer_model"), all_ids);
    assert_eq!(enum_ids("designer_model"), designer_ids);
    let expected_efforts: Vec<String> = ALL_EFFORTS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(enum_ids("reviewer_effort"), expected_efforts);
    assert_eq!(enum_ids("implementer_effort"), expected_efforts);
    assert_eq!(enum_ids("designer_effort"), expected_efforts);

    for model in MODEL_CATALOGUE {
        let roles: &[&str] = if model.designer_allowed {
            &["reviewer", "implementer", "designer"]
        } else {
            &["reviewer", "implementer"]
        };
        for &role in roles {
            let model_key = format!("{role}_model");
            let effort_key = format!("{role}_effort");
            let mut base = serde_json::Map::new();
            base.insert(model_key.clone(), Value::String(model.id.to_owned()));
            assert!(
                validator.is_valid(&Value::Object(base.clone())),
                "config.schema.json rejected {model_key}={}",
                model.id
            );
            for &effort in ALL_EFFORTS {
                let mut with_effort = base.clone();
                with_effort.insert(effort_key.clone(), Value::String(effort.to_owned()));
                assert_eq!(
                    validator.is_valid(&Value::Object(with_effort)),
                    model.supports_effort(effort),
                    "schema/catalogue mismatch for {model_key}={} {effort_key}={effort}",
                    model.id
                );
            }
        }
    }

    let qa_schema: Value = serde_json::from_str(
        &fs::read_to_string(pair_dir.join("qa-assessment.schema.json"))
            .expect("read qa-assessment.schema.json"),
    )
    .expect("parse qa-assessment.schema.json");
    let qa_harnesses: Vec<&str> =
        qa_schema["properties"]["reviewer"]["properties"]["harness"]["enum"]
            .as_array()
            .expect("qa reviewer.harness enum")
            .iter()
            .filter_map(Value::as_str)
            .collect();
    let expected_harnesses: Vec<&str> = HarnessKind::ALL.iter().map(|h| h.as_str()).collect();
    assert_eq!(qa_harnesses, expected_harnesses);
}

#[test]
fn context_schema_accepts_optional_refinement_roles() {
    let mut context = json!({
        "skill": "coordinator",
        "sources": {"repo": "origin", "checkout": "cwd"},
    });
    validate_command_result("v2-context", &context).unwrap();
    context["roles"] = json!({
        "drafter": {
            "model": "gemini-4-neon",
            "effort": "high",
            "harness": "agy",
            "subagent_model": "Gemini Neon (High)",
        },
        "verifier": null,
    });
    validate_command_result("v2-context", &context).unwrap();

    let mut scoped = context.clone();
    scoped["roles"]["harnesses"] = json!({
        "agy": {"drafter": context["roles"]["drafter"], "verifier": null},
    });
    validate_command_result("v2-context", &scoped).unwrap();
    scoped["roles"]["harnesses"]["unknown"] = json!({"drafter": null, "verifier": null});
    assert!(validate_command_result("v2-context", &scoped).is_err());

    for (key, value) in [
        ("harness", json!("unknown")),
        ("subagent_model", Value::Null),
        ("source", json!("local")),
    ] {
        let mut invalid = context.clone();
        invalid["roles"]["drafter"][key] = value;
        assert!(validate_command_result("v2-context", &invalid).is_err());
    }
    context["roles"].as_object_mut().unwrap().remove("verifier");
    assert!(validate_command_result("v2-context", &context).is_err());
}

#[test]
fn agy_fallback_schema_and_command_results_enforce_constraints_and_compat() {
    use foreman_host_config::models::{ALL_EFFORTS, fallback_efforts};
    use foreman_protocol::HarnessKind;

    for &harness in HarnessKind::ALL {
        let h_str = harness.as_str();
        for &effort in ALL_EFFORTS {
            let yaml = format!(
                "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\nimplementer:\n  fallbacks:\n    - name: {h_str}-route\n      provider: openrouter\n      harness: {h_str}\n      model: provider/model\n      effort: {effort}\n"
            );
            let res = foreman_contract::parse_config(&yaml);
            let expected_ok = fallback_efforts(harness).contains(&effort);
            assert_eq!(
                res.is_ok(),
                expected_ok,
                "fallback harness={h_str} effort={effort} expected_ok={expected_ok}"
            );
            if let Ok(parsed) = res {
                let fb = &parsed.implementer.fallbacks.expect("fallbacks")[0];
                assert_eq!(fb.harness, harness);
                assert_eq!(fb.effort.as_deref(), Some(effort));
            }
        }
    }

    for bad_extra in [
        "context_window_tokens: 100000",
        "auto_compact_window_tokens: 100000",
        "max_output_tokens: 4096",
    ] {
        let yaml = format!(
            "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\nimplementer:\n  fallbacks:\n    - name: agy-bad\n      provider: openrouter\n      harness: agy\n      model: google/gemini-4-neon\n      {bad_extra}\n"
        );
        assert!(
            foreman_contract::parse_config(&yaml).is_err(),
            "expected agy fallback with `{bad_extra}` to fail schema validation"
        );
    }
}

#[test]
fn stop_result_accepts_every_lane_exit_outcome() {
    let stop = |exit: Value| {
        validate_command_result(
            "stop",
            &json!({
                "attempt_id": "attempt-1",
                "repo": "example/app",
                "issue": 1,
                "dry_run": false,
                "previous_state": "running",
                "new_state": "exited",
                "capability_revoked": true,
                "exit": exit
            }),
        )
    };

    for (exit, valid) in [
        (json!(null), true),
        (json!({ "outcome": "exited", "code": 0 }), true),
        (json!({ "outcome": "signaled", "signal": 15 }), true),
        (json!({ "outcome": "unknown" }), true),
        (json!({ "outcome": "exited" }), false),
        (json!({ "outcome": "signaled", "code": 15 }), false),
        (json!({ "outcome": "unknown", "code": 0 }), false),
    ] {
        assert_eq!(stop(exit.clone()).is_ok(), valid, "exit={exit}");
    }
}

#[test]
fn command_results_reject_removed_v1_shapes() {
    for (command, result) in [
        (
            "notify",
            json!({
                "dry_run": false,
                "issue": 1,
                "action": "recorded",
                "reasons": [],
                "causes": []
            }),
        ),
        (
            "notify",
            json!({
                "action": "refused",
                "notice": null,
                "max_notices": 2,
                "status": null,
                "stopped": null,
                "issue": 1,
                "harness": null,
                "thread_id": null,
                "dry_run": false,
                "reasons": [],
                "evidence": {
                    "alive": false,
                    "phase": "exited",
                    "attempts": null,
                    "lineage": { "root": 1, "issues": [1], "attempts": 1 },
                    "thread_id": null,
                    "outcome": null,
                    "outcome_reasons": [],
                    "pr": null,
                    "last_event_at": null,
                    "pushed_since_last_event": null,
                    "command_since_last_event": null
                },
                "attempt": null,
                "max_attempts": 2,
                "prompt": null,
                "argv": null,
                "cwd": "/tmp/app",
                "artefacts": {
                    "launcher": "launcher.json",
                    "jsonl": "lane.jsonl",
                    "report": "report.md",
                    "result": "result.json",
                    "stderr": "stderr.log"
                },
                "launcher": null,
                "archived": [],
                "pid": null,
                "route": "primary",
                "route_environment": []
            }),
        ),
        (
            "capacity",
            json!({
                "routes": [{ "route": "primary", "state": "available" }],
                "selected": "primary"
            }),
        ),
        (
            "capacity-clear",
            json!({
                "route": "primary",
                "role": "implementer",
                "dry_run": true,
                "cleared": true
            }),
        ),
    ] {
        assert!(
            validate_command_result(command, &result).is_err(),
            "{command} accepted {result}"
        );
    }
}

#[test]
fn contract_and_host_registry_reserve_the_same_provider_ids() {
    assert_eq!(
        foreman_contract::config::RESERVED_PROVIDER_IDS,
        foreman_host_config::providers::RESERVED_PROVIDER_IDS
    );
}
