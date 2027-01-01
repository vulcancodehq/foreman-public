use std::cell::RefCell;
use std::fs::Permissions;
use std::future::Future as _;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Once};
use std::task::Poll;

use foreman_contract::body::valid_foreman_block;
use foreman_contract::lint::{Severity, lint_snapshot};
use foreman_contract::snapshot::parse_fixture_yaml;
use foreman_coordinatord::config::CoordinatorConfig;
use foreman_coordinatord::engine::{Engine, Mode, stop_offline};
use foreman_coordinatord::judge::{JudgeError, JudgeProfile, JudgeRole};
use foreman_coordinatord::notify::is_scrubbed;
use foreman_coordinatord::scope::GoalPolicy;
use foreman_coordinatord::state::{HandoffState, Reservation, Work, WorkState};
use foreman_protocol::HarnessKind;
use serde_json::{Value, json};

use crate::support::{
    DRAFT, Facts, HEAD, ISSUE, JUDGE, Launch, MAIN, NOW, PR, REPO, REPO_CONFIG, Session, World,
    check, file, issue, pass_verdict, verdict,
};

fn refused(world: &World) -> bool {
    let engine = world.engine();
    let refused = world.rt.block_on(engine.startup()).is_err();
    world.rt.block_on(engine.state().shutdown()).unwrap();
    refused
}

/// A lane of the coordinator that left an open pull request behind.
pub fn handed_back(world: &World) -> Engine {
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    {
        let mut facts = world.facts();
        assert_eq!(facts.launches(), 1);
        facts.batch.clear();
        facts.open_pull();
        let lane = facts.lanes.last_mut().unwrap();
        lane["state"] = json!("exited");
        lane["pr_number"] = json!(PR);
    }
    engine
}

fn lint_errors(body: &str) -> Vec<String> {
    let indent = |text: &str, by: usize| {
        let pad = " ".repeat(by);
        text.lines()
            .map(|line| format!("{pad}{line}\n"))
            .collect::<String>()
    };
    let fixture = format!(
        "description: bridge\nconfig: |\n{}snapshot:\n  milestones:\n    - {{ number: 27, title: v1.x System health, state: OPEN }}\n  issues:\n    - number: 1\n      title: Control\n    - number: {ISSUE}\n      title: 'Performance regression: store_listing_page'\n      type: Bug\n      milestone: {{ title: v1.x System health, state: OPEN }}\n      labels: ['area: web', 'priority: p1', perf-regression, 'spec: draft']\n      body: |\n{}expect: []\n",
        indent(REPO_CONFIG, 2),
        indent(body, 8),
    );
    let snapshot = parse_fixture_yaml(&fixture).unwrap().snapshot;
    let subject = format!("#{ISSUE}");
    lint_snapshot(&snapshot, None)
        .findings
        .into_iter()
        .filter(|finding| finding.severity == Severity::Error && finding.subject == subject)
        .map(|finding| format!("{}: {}", finding.rule, finding.message))
        .collect()
}

#[test]
fn a_filed_bug_becomes_one_verified_lane_and_one_handoff() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    let filed = world.facts().issues[&ISSUE]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(lint_errors(&filed), Vec::<String>::new());
    let engine = world.started();

    world.pass(&engine).unwrap();
    {
        let asked = world.judge.asked.lock().unwrap();
        let roles: Vec<_> = asked.iter().map(|(role, _)| *role).collect();
        assert_eq!(roles, [JudgeRole::Drafter, JudgeRole::Verifier]);
        assert_eq!(asked[1].1["draft_markdown"], DRAFT);
        for (_, context) in asked.iter() {
            assert_eq!(context["main"], MAIN);
            assert!(!context.to_string().contains("gh issue view"));
        }
        let facts = world.facts();
        let applied: Vec<_> = facts
            .calls
            .iter()
            .filter(|(op, _)| op == "refine.apply")
            .map(|(_, params)| {
                let fields = ["dry_run", "draft_body", "verified_sha256"];
                fields.map(|field| params[field].clone())
            })
            .collect();
        let sha256 = foreman_contract::sha256::sha256_hex(DRAFT.as_bytes());
        assert_eq!(
            applied,
            [
                [json!(true), json!(DRAFT), Value::Null],
                [json!(false), json!(DRAFT), json!(sha256)],
            ]
        );
        let refined = facts.issues[&ISSUE]["body"].as_str().unwrap();
        assert!(valid_foreman_block(refined).unwrap().lane.is_some());
    }

    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    {
        let mut facts = world.facts();
        facts.batch.clear();
        facts.open_pull();
        facts.lanes[0]["state"] = json!("exited");
        facts.lanes[0]["pr_number"] = json!(PR);
    }
    for _ in 0..3 {
        world.pass(&engine).unwrap();
    }
    let facts = world.facts();
    assert_eq!(
        facts.telegram,
        [
            "foreman ready_for_founder\ncase store_listing_page\nissue 3576\npr 40\ncommit abcdef012345"
        ]
    );
    assert_eq!(facts.count("github-write"), 0);
    drop(facts);
    assert_eq!(world.wakes(), 2);
}

#[test]
fn nothing_actionable_in_scope_asks_no_judge() {
    let world = World::new();
    {
        let mut facts = world.facts();
        facts
            .issues
            .insert(8, issue(8, "Rewrite the engine", &[], "x"));
        facts
            .issues
            .insert(9, issue(9, "Main is red", &["area: web"], "x"));
        facts.batch = vec![8];
        facts.candidates = vec![8];
        facts.prerequisites = vec![9];
        facts.reconcile = vec![
            json!({"action": "review_notice", "notice_id": "n", "kind": "info", "message": "m"}),
            json!({"action": "wake_check_failed", "pr_number": 12, "issue": 8, "failed_checks": ["check"]}),
        ];
    }
    let engine = world.started();
    for cursor in 2..6 {
        world.facts().cursor = cursor;
        world.pass(&engine).unwrap();
    }
    assert_eq!(world.wakes(), 0);
    assert_eq!(world.facts().launches(), 0);
    let mut told = world.facts().telegram.clone();
    told.sort();
    assert_eq!(
        told,
        [
            "foreman needs_decision\nreason outside_goal\nissue 8",
            "foreman needs_decision\nreason outside_goal\nissue 9"
        ]
    );
}

#[test]
fn a_draft_that_cannot_be_trusted_is_never_applied() {
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let revise = verdict(json!({"verdict": "revise", "findings": [finding]}));
    let touching = |path: &str| verdict(json!({"touches": [path]}));
    let blocked = verdict(json!({"founder_questions": true, "questions": ["Which limit?"]}));
    let unflagged = verdict(json!({
        "investigation_questions": true, "questions": ["Who calls it? Founder call: which limit?"],
    }));
    let blocked_revise =
        verdict(json!({"verdict": "revise", "findings": [finding], "founder_questions": true}));
    let drafted = json!({"draft_markdown": DRAFT});
    let without_lane = json!({"draft_markdown": "## Choices made\n\n- x"});
    for (name, draft, verdict, wakes, alert) in [
        (
            "no lane block",
            without_lane,
            pass_verdict(),
            3,
            "needs_decision",
        ),
        (
            "rejected twice",
            drafted.clone(),
            revise,
            4,
            "needs_decision",
        ),
        (
            "founder question",
            drafted.clone(),
            blocked,
            2,
            "needs_decision",
        ),
        (
            "founder question flagged as an investigation",
            drafted.clone(),
            unflagged,
            2,
            "needs_decision",
        ),
        (
            "founder question beside findings",
            drafted.clone(),
            blocked_revise,
            2,
            "needs_decision",
        ),
        (
            "acceptance input",
            drafted.clone(),
            touching("e2e/seed-display.json"),
            2,
            "ui_qa_required",
        ),
        (
            "migration",
            drafted,
            touching("db/migrations/2.sql"),
            2,
            "needs_decision",
        ),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        world.answer(move |request| {
            Ok(match request.role {
                JudgeRole::Drafter => draft.clone(),
                _ => verdict.clone(),
            })
        });
        let engine = world.started();
        for _ in 0..3 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), wakes, "{name}");
        let live = world
            .facts()
            .calls
            .iter()
            .any(|(op, params)| op == "refine.apply" && params["dry_run"] == false);
        assert!(!live, "{name}");
        assert_eq!(world.alerts(), [alert], "{name}");
    }
}

thread_local! {
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct ThreadLog;

impl io::Write for ThreadLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOG.with_borrow_mut(|log| log.extend_from_slice(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn record_logs() {
    static SUBSCRIBER: Once = Once::new();
    SUBSCRIBER.call_once(|| {
        tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_writer(|| ThreadLog)
            .init();
    });
    LOG.take();
}

fn refinements(message: &str) -> Vec<Value> {
    String::from_utf8(LOG.take())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["target"] == "foreman_coordinatord::refine")
        .map(|mut event| event["fields"].take())
        .filter(|fields| fields["message"] == message)
        .collect()
}

#[test]
fn each_verification_logs_what_only_the_verifier_found() {
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let answer = |result: &str, findings: &[&Value], touches: &[&str], founder: bool| {
        verdict(json!({
            "verdict": result, "findings": findings, "touches": touches, "founder_questions": founder,
        }))
    };
    let logged =
        |round: u8, verdict: &str, findings: u8, only: u8, gates: [bool; 2], open: bool| {
            let [visual, migration] = gates;
            json!({
                "message": "verified a draft",
                "issue": ISSUE,
                "draft_round": round,
                "coordinator_route": "unattended_judge",
                "verdict": verdict,
                "findings_count": findings,
                "drafter_touches_count": 1,
                "verifier_touches_count": 1,
                "verifier_only_touches_count": only,
                "verifier_only_gate_hit": visual || migration,
                "verifier_only_visual_gate_hit": visual,
                "verifier_only_migration_gate_hit": migration,
                "founder_questions": open,
                "investigation_questions": false,
                "lint_repairs_used": 0,
            })
        };
    let drafted = "web/server/listing.ts";
    let (ui, sql) = ("web/app/page.tsx", "db/migrations/2.sql");
    let no_gate = [false, false];
    for (name, answers, expected) in [
        (
            "held at the visual gate",
            vec![answer("pass", &[], &[ui], false)],
            vec![logged(1, "pass", 0, 1, [true, false], false)],
        ),
        (
            "revised, then passed",
            vec![
                answer("revise", &[&finding], &["web/server/cache.ts"], false),
                answer("pass", &[], &["./web//server/listing.ts"], false),
            ],
            vec![
                logged(1, "revise", 1, 1, no_gate, false),
                logged(2, "pass", 0, 0, no_gate, false),
            ],
        ),
        (
            "held at the migration gate",
            vec![answer("pass", &[], &[sql], false)],
            vec![logged(1, "pass", 0, 1, [false, true], false)],
        ),
        (
            "held for a question",
            vec![answer("pass", &[], &[drafted], true)],
            vec![logged(1, "pass", 0, 0, no_gate, true)],
        ),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        let answers = Mutex::new(answers.into_iter());
        world.answer(move |request| {
            Ok(match request.role {
                JudgeRole::Drafter => json!({"draft_markdown": DRAFT}),
                _ => answers.lock().unwrap().next().unwrap(),
            })
        });
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(refinements("verified a draft"), expected, "{name}");
    }
}

#[test]
fn a_draft_needs_no_refresh_time_but_every_other_lane_field_is_checked() {
    let stamp = "  refreshed_at: \"2026-12-26T00:00:00Z\"\n";
    let template = DRAFT.replace(stamp, "");
    assert_ne!(template, DRAFT);
    let touching = |path: &str| template.replace("web/server/listing.ts#readPage", path);
    for (name, draft, alert) in [
        ("template", template.clone(), None),
        ("with a refresh time", DRAFT.to_owned(), None),
        (
            "acceptance input",
            touching("e2e/seed-display.json"),
            Some("ui_qa_required"),
        ),
        (
            "migration",
            touching("db/migrations/2.sql"),
            Some("needs_decision"),
        ),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        let markdown = draft.clone();
        world.answer(move |request| {
            Ok(match request.role {
                JudgeRole::Drafter => json!({"draft_markdown": markdown}),
                _ => pass_verdict(),
            })
        });
        let engine = world.started();
        world.pass(&engine).unwrap();
        let wakes = if alert.is_some() { 1 } else { 2 };
        assert_eq!(world.wakes(), wakes, "{name}");
        let applied: Vec<_> = world
            .facts()
            .calls
            .iter()
            .filter(|(op, _)| op == "refine.apply")
            .map(|(_, params)| (params["dry_run"].clone(), params["draft_body"].clone()))
            .collect();
        let expected = match alert {
            None => vec![(json!(true), json!(draft)), (json!(false), json!(draft))],
            Some(_) => vec![],
        };
        assert_eq!(applied, expected, "{name}");
        assert_eq!(world.alerts(), Vec::from_iter(alert), "{name}");
    }

    for (name, draft, reason) in [
        (
            "unknown key",
            template.replace("  reads: []", "  surprise: 1"),
            "surprise",
        ),
        ("invalid base", template.replace("1111111", "main"), "base"),
        (
            "touches of another type",
            template.replace("[\"web/server/listing.ts#readPage\"]", "[1]"),
            "touches",
        ),
        (
            "invalid refresh time",
            DRAFT.replace("2026-12-26T00:00:00Z", "soon"),
            "refreshed_at",
        ),
        (
            "invalid YAML",
            template.replace("  reads: []", "  reads: ["),
            "line",
        ),
        (
            "no lane",
            "## Foreman\n\n```yaml\nnot_before: \"2026-12-26\"\n```\n".to_owned(),
            "no `lane`",
        ),
        ("no fence", "## Foreman\n\nlane\n".to_owned(), "fence"),
        ("no section", "## Choices made\n".to_owned(), "section"),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        let (rejected, corrected) = (draft.clone(), template.clone());
        world.answer(move |request| {
            Ok(match request.role {
                JudgeRole::Drafter if request.context["correction"].is_null() => {
                    json!({"draft_markdown": rejected})
                }
                JudgeRole::Drafter => json!({"draft_markdown": corrected}),
                _ => pass_verdict(),
            })
        });
        let engine = world.started();
        world.pass(&engine).unwrap();
        let asked = world.judge.asked.lock().unwrap();
        let roles: Vec<_> = asked.iter().map(|(role, _)| *role).collect();
        assert_eq!(
            roles,
            [JudgeRole::Drafter, JudgeRole::Drafter, JudgeRole::Verifier],
            "{name}"
        );
        let correction = &asked[1].1["correction"];
        assert_eq!(correction["draft_markdown"], draft, "{name}");
        let evidence = correction["findings"][0]["evidence"].as_str().unwrap();
        assert!(evidence.contains(reason), "{name}: {evidence}");
    }
}

fn gap(rule: &str) -> Value {
    json!({"section": "Choices made", "rule": rule, "message": format!("{rule} fixture")})
}

/// The refusal that `foremand` answers for `gaps`, which it repeats as findings.
fn gaps(rules: &[&str]) -> Value {
    let findings = rules
        .iter()
        .map(|rule| format!("Choices made: {rule} fixture"));
    json!({
        "gaps": rules.iter().map(|rule| gap(rule)).collect::<Vec<_>>(),
        "findings": findings.collect::<Vec<_>>(),
    })
}

/// Answers with `drafts` in turn, and with `verdicts` in turn. The last one of each repeats.
fn scripted(world: &World, drafts: Vec<String>, verdicts: Vec<Value>) {
    let next = |used: &Mutex<usize>, len: usize| {
        let mut used = used.lock().unwrap();
        let index = (*used).min(len - 1);
        *used += 1;
        index
    };
    let (drafted, verified) = (Mutex::new(0), Mutex::new(0));
    world.answer(move |request| {
        Ok(match request.role {
            JudgeRole::Drafter => {
                json!({"draft_markdown": drafts[next(&drafted, drafts.len())]})
            }
            _ => verdicts[next(&verified, verdicts.len())].clone(),
        })
    });
}

pub fn roles(world: &World) -> Vec<JudgeRole> {
    let asked = world.judge.asked.lock().unwrap();
    asked.iter().map(|(role, _)| *role).collect()
}

fn hold_reasons() -> Vec<Value> {
    let held = refinements("held a draft");
    held.iter()
        .map(|fields| fields["hold_reason"].clone())
        .collect()
}

#[test]
fn mechanical_refusals_are_repaired_before_one_verifier_sees_the_passing_bytes() {
    use JudgeRole::{Drafter, Verifier};
    let mut cases = vec![
        (
            "rule",
            vec![gaps(&["evidence-plan"])],
            None,
            vec![Drafter, Drafter, Verifier],
        ),
        (
            "missing callers",
            vec![gaps(&["callers-required"])],
            None,
            vec![Drafter, Drafter, Verifier],
        ),
        (
            "missing callers from an older foremand",
            vec![gaps(&["architecture-callers"])],
            None,
            vec![Drafter, Drafter, Verifier],
        ),
        (
            "two in a row",
            vec![
                gaps(&["refinement-path"]),
                gaps(&["choice-contradiction", "scope-fanout"]),
            ],
            None,
            vec![Drafter, Drafter, Drafter, Verifier],
        ),
        (
            "exhausted",
            vec![gaps(&["evidence-plan"]); 3],
            None,
            vec![Drafter; 3],
        ),
        (
            "none allowed",
            vec![gaps(&["evidence-plan"])],
            Some(0),
            vec![Drafter],
        ),
    ];
    for finding in [
        "missing or empty Choices made",
        "missing Foreman",
        "Foreman needs one yaml fence",
        "draft Foreman must contain only lane",
        "draft lane must not declare not_before or deadline",
        "draft lane needs a quoted base SHA",
        "draft contains HTML-escaped &lt; outside code; unescape the draft and apply again",
        "invalid YAML: did not find expected key at line 3",
        "invalid lane: reads is missing",
        "draft has an unclosed fence at line 3 (```yaml); close it and apply again",
        "unknown section: Notes",
        "duplicate section: Foreman",
        "malformed decision heading: Decision, soon",
        "missing existing choice: \"Keep it\"; keep it or declare a Dropped choice with a reason",
    ] {
        let refusals = vec![json!({"findings": [finding]})];
        cases.push((finding, refusals, None, vec![Drafter, Drafter, Verifier]));
    }
    for (name, refusals, allowed, asked) in cases {
        let mut world = World::new();
        if let Some(allowed) = allowed {
            world.budgets["max_lint_repairs"] = json!(allowed);
        }
        {
            let mut facts = world.facts();
            facts.candidates = vec![ISSUE];
            facts.preview_refusals = refusals.clone().into();
        }
        let drafts: Vec<_> = (0..4)
            .map(|n| format!("{DRAFT}- Note: draft {n}.\n"))
            .collect();
        scripted(&world, drafts.clone(), vec![pass_verdict()]);
        let revision = issue_revision(&world);
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        let held = hold_reasons();
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), asked, "{name}");
        let judged = world.judge.asked.lock().unwrap();
        assert_eq!(judged.get(1).is_some(), asked.len() > 1);
        if let Some((_, context)) = judged.get(1) {
            assert_eq!(context["correction"]["draft_markdown"], drafts[0], "{name}");
            let findings = context["correction"]["findings"].as_array().unwrap();
            assert_eq!(findings.len(), 1, "{name}: a gap is reported once");
        }
        let state = work_state(&world, &engine, &revision);
        if asked.last() == Some(&Verifier) {
            let passing = &drafts[refusals.len()];
            assert_eq!(
                judged.last().unwrap().1["draft_markdown"],
                *passing,
                "{name}"
            );
            let facts = world.facts();
            let live = facts
                .calls
                .iter()
                .rfind(|(op, _)| op == "refine.apply")
                .unwrap();
            assert_eq!(live.1["draft_body"], *passing, "{name}");
            assert_eq!(live.1["dry_run"], false, "{name}");
            assert_eq!(state, Some(WorkState::Done), "{name}");
            assert_eq!(held, Vec::<Value>::new(), "{name}");
        } else {
            assert_eq!(state, Some(WorkState::Failed), "{name}");
            assert_eq!(held, ["lint_repairs_exhausted"], "{name}");
            assert_eq!(live_applies(&world), 0, "{name}");
            assert_eq!(world.alerts(), ["needs_decision"], "{name}");
        }
    }
}

#[test]
fn lint_repairs_are_counted_over_all_draft_rounds() {
    use JudgeRole::{Drafter, Verifier};
    let mut world = World::new();
    world.budgets["max_wakes_per_issue"] = json!(7);
    world.facts().candidates = vec![ISSUE];
    world.facts().preview_refusals = [gaps(&["evidence-plan"]), gaps(&["evidence-plan"])].into();
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let broken = "## Choices made\n\n- x\n".to_owned();
    let good = DRAFT.to_owned();
    scripted(
        &world,
        vec![good.clone(), good.clone(), good, broken],
        vec![verdict(json!({"verdict": "revise", "findings": [finding]}))],
    );
    let engine = world.started();
    record_logs();
    world.pass(&engine).unwrap();
    assert_eq!(
        roles(&world),
        [Drafter, Drafter, Drafter, Verifier, Drafter]
    );
    assert_eq!(
        refinements("held a draft"),
        [json!({
            "message": "held a draft", "issue": ISSUE, "draft_round": 2, "lint_repairs_used": 2,
            "hold_reason": "lint_repairs_exhausted",
        })]
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Between {
    Passes,
    Restart,
    Edit,
    Midnight,
}

#[test]
fn a_revision_pays_for_each_repair_whose_wake_was_granted() {
    use Between::{Edit, Midnight, Passes, Restart};
    let (lint, stale) = (|| gaps(&["evidence-plan"]), || gaps(&["draft-stale"]));
    let spent = || vec![lint(), lint(), stale(), lint()];
    let left = || vec![lint(), stale(), lint()];
    let edited = vec![lint(), lint(), stale(), lint(), lint()];
    let denied = vec![stale(), lint(), lint()];
    for (name, refusals, stopped_wake, passes, between, paid, drafts, applied) in [
        ("spent", spent(), None, 1, Passes, 2, 4, 0),
        ("spent, restarted", spent(), None, 1, Restart, 2, 4, 0),
        ("one left", left(), None, 1, Passes, 1, 4, 1),
        ("one left, restarted", left(), None, 1, Restart, 1, 4, 1),
        ("new revision", edited, None, 1, Edit, 2, 6, 1),
        (
            "denied by the daily cap",
            denied,
            None,
            3,
            Midnight,
            1,
            4,
            1,
        ),
        ("stopped", vec![lint(); 3], Some(2), 1, Restart, 1, 4, 0),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        if between == Midnight {
            world.budgets["max_daily_wakes"] = json!(3);
        }
        world.facts().candidates = vec![ISSUE];
        world.facts().preview_refusals = refusals.into();
        let wake = Mutex::new(0);
        world.answer(move |request| {
            let mut wake = wake.lock().unwrap();
            *wake += 1;
            if Some(*wake) == stopped_wake {
                return Err(JudgeError::Stopped);
            }
            Ok(match request.role {
                JudgeRole::Drafter => json!({"draft_markdown": DRAFT}),
                _ => pass_verdict(),
            })
        });
        let key = format!("refine:{ISSUE}:{}", issue_revision(&world));
        let mut engine = world.started();
        record_logs();
        for _ in 0..passes {
            world.pass(&engine).unwrap();
        }
        let work = world.rt.block_on(engine.state().work(&key)).unwrap();
        let work = work.unwrap();
        assert_eq!(work.state, WorkState::Active, "{name}");
        let payload: Value = serde_json::from_str(&work.payload).unwrap();
        assert_eq!(payload["lint_repairs"], paid, "{name}");
        match between {
            Passes => {}
            Restart => engine = world.restart(engine),
            Edit => edit_issue_body(&world, "edited"),
            Midnight => world.clock.advance(86_400),
        }
        world.pass(&engine).unwrap();
        let drafter = |role: &&JudgeRole| **role == JudgeRole::Drafter;
        assert_eq!(
            roles(&world).iter().filter(drafter).count(),
            drafts,
            "{name}"
        );
        assert_eq!(world.wakes(), drafts + applied, "{name}");
        assert_eq!(live_applies(&world), applied, "{name}");
        let exhausted = vec!["lint_repairs_exhausted"; 1 - applied];
        assert_eq!(hold_reasons(), exhausted, "{name}");
    }
}

#[test]
fn a_readable_or_legacy_payload_leaves_the_repairs_it_did_not_spend() {
    for (payload, drafts) in [
        ("", 3),
        (r#"{"v":1,"lint_repairs":0}"#, 3),
        (r#"{"v":1,"lint_repairs":1,"later":true}"#, 2),
        (r#"{"v":1,"lint_repairs":9}"#, 1),
        (
            r#"{"v":1,"lint_repairs":1,"retry_count":2,"last_error_code":"unavailable"}"#,
            2,
        ),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        world.facts().preview_refusals = vec![gaps(&["evidence-plan"]); 3].into();
        let engine = world.started();
        store_work(&world, &engine, WorkState::Active, payload.to_owned());
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), vec![JudgeRole::Drafter; drafts], "{payload}");
        assert_eq!(world.alerts(), ["needs_decision"], "{payload}");
    }
}

#[test]
fn work_that_cannot_be_read_goes_to_the_founder_without_a_judge() {
    let later = json!({"v": 2, "lint_repairs": 0, "retry_after": NOW + 300});
    let waiting = json!({
        "v": 1, "lint_repairs": 0, "phase": "drafter", "retry_count": 1,
        "retry_after": NOW + 300, "last_error_code": "timed_out", "base_sha": MAIN,
    });
    let next =
        json!({"job": "repair", "findings": [{"quote": "q", "evidence": "e", "correction": "c"}]});
    let deferred = json!({"v": 1, "lint_repairs": 0, "retry_count": 0, "pending": {
        "markdown": DRAFT, "sha256": foreman_contract::sha256::sha256_hex(DRAFT.as_bytes()),
        "base_sha": MAIN, "draft_round": 1, "next": next,
    }});
    let without = |row: &Value, path: &str, key: &str| {
        let mut row = row.clone();
        let fields = row.pointer_mut(path).unwrap().as_object_mut().unwrap();
        fields.remove(key).unwrap();
        row.to_string()
    };
    let with = |path: &str, value: Value| {
        let mut row = deferred.clone();
        let (parent, key) = path.rsplit_once('/').unwrap();
        row.pointer_mut(parent).unwrap()[key] = value;
        row.to_string()
    };
    let retried = |phase: &str, count: u32| {
        let mut row = waiting.clone();
        row["phase"] = json!(phase);
        row["retry_count"] = json!(count);
        row["retry_after"] = json!(NOW);
        row.to_string()
    };
    let mut both = waiting.clone();
    both["pending"] = deferred["pending"].clone();
    let mut active = vec![
        later.to_string(),
        both.to_string(),
        without(&deferred, "", "lint_repairs"),
        without(&deferred, "/pending", "next"),
        without(&deferred, "/pending", "draft_round"),
        without(&deferred, "/pending/next", "job"),
        without(&deferred, "/pending/next", "findings"),
        with("/pending/next/findings", json!([])),
        with("/pending/next/job", json!("apply")),
        with("/pending/next/job", json!("verify")),
        with("/pending/next", json!({"job": "verify", "later": true})),
        with("/pending/next/later", json!(true)),
        with("/pending/later", json!(true)),
        with("/pending/draft_round", json!(0)),
        with("/pending/draft_round", json!(5)),
        with("/retry_count", json!(1)),
        retried("drafter", 4),
        retried("wake", 1),
        json!({"v": 1, "lint_repairs": 0, "retry_count": 4, "last_error_code": "timed_out"})
            .to_string(),
    ];
    for key in [
        "phase",
        "retry_count",
        "retry_after",
        "last_error_code",
        "base_sha",
    ] {
        active.push(without(&waiting, "", key));
    }
    active.extend(["{", "null", r#"{"lint_repairs":0}"#].map(str::to_owned));
    let active = active
        .into_iter()
        .map(|payload| (WorkState::Active, payload));
    let verified = ["", "{", r#"{"markdown":"x"}"#].map(|p| (WorkState::Verified, p.to_owned()));
    for (state, payload) in active.chain(verified) {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        let revision = issue_revision(&world);
        let engine = world.started();
        store_work(&world, &engine, state, payload.clone());
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(hold_reasons(), ["corrupt_work"], "{payload}");
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 0, "{payload}");
        assert_eq!(world.facts().count("refine.brief"), 0, "{payload}");
        assert_eq!(world.facts().count("refine.apply"), 0, "{payload}");
        let settled = work_state(&world, &engine, &revision);
        assert_eq!(settled, Some(WorkState::Failed), "{payload}");
        assert_eq!(world.alerts(), ["needs_decision"], "{payload}");
    }
}

#[test]
fn a_draft_for_the_founder_holds_before_its_preview() {
    let gated = DRAFT.replace("web/server/listing.ts#readPage", "web/app/page.tsx");
    let without_lane = "## Open questions\n\n* Founder call: which limit?\n".to_owned();
    let mut cases = vec![
        (gated, "gated_touches", "ui_qa_required"),
        (without_lane, "founder_questions", "needs_decision"),
    ];
    for questions in [
        "- Founder call: which limit?",
        "founder CALL: which limit?",
        "- Investigation: who calls it?\n- Founder call: which limit?",
        "- Investigation: who calls it? Founder call: which limit?",
        "- Investigation: who calls it? **FOUNDER  Call** : which limit?",
        "- Investigation: who calls it? **Founder call:** which limit?",
        "- Investigation: who calls it? (_Founder_ `call`: which limit?)",
        "- Which limit?",
        "- Investigation: who\n  calls it?",
        "Investigation:",
        "None\n\n## Open questions\n\nFounder call: which limit?",
    ] {
        let draft = format!("{DRAFT}\n## Open questions\n\n{questions}\n");
        cases.push((draft, "founder_questions", "needs_decision"));
    }
    for (draft, reason, alert) in cases {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        scripted(&world, vec![draft.clone()], vec![pass_verdict()]);
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(hold_reasons(), [reason], "{draft}");
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), [JudgeRole::Drafter], "{draft}");
        assert_eq!(world.facts().count("refine.apply"), 0, "{draft}");
        assert_eq!(world.alerts(), [alert], "{draft}");
    }
}

#[test]
fn a_draft_without_a_question_is_previewed() {
    for tail in [
        "## Open questions\n",
        "## Open questions\n\nNone\n",
        "## Open questions\n\nnone.\n",
        "```md\n## Open questions\n\nFounder call: x\n```\n",
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        scripted(
            &world,
            vec![format!("{DRAFT}\n{tail}")],
            vec![pass_verdict()],
        );
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "{tail}");
        assert_eq!(live_applies(&world), 1, "{tail}");
    }
}

#[test]
fn other_preview_refusals_spend_no_repair() {
    let reasons = |reason: &str| json!({"reasons": [reason]});
    let findings = |finding: &str| json!({"findings": [finding]});
    let beside = |rule: &str, finding: &str| json!({"gaps": [gap(rule)], "findings": [finding]});
    let deferred = vec![
        gaps(&["draft-stale"]),
        gaps(&["evidence-plan", "draft-stale"]),
        reasons("stale issue body: expected revision a, live revision b"),
        reasons("default branch SHA unavailable"),
    ];
    let decided = vec![
        reasons("default branch SHA unavailable due to policy"),
        reasons("stale issue body: closed by policy"),
        findings("missing Foreman approval from founder"),
        findings("missing or empty Choices made by the founder"),
        findings("Foreman needs one yaml fence and a grant"),
        findings("draft Foreman must contain only lanes of the goal"),
        findings("draft lane must not declare this path"),
        findings("draft lane needs a quoted base SHA and a grant"),
        findings("empty touches needs a founder"),
        findings("draft contains HTML-escaped &lt; that policy forbids"),
        findings("choices-after-decision: ask the founder"),
        findings("Decisions needs dated Decision from the founder"),
        findings("missing existing choice: ask the founder"),
        reasons("#3576 is outside the goal"),
        reasons("#3576 has an excluded label"),
        gaps(&["performance-grant-missing"]),
        gaps(&["scope-amendment-unauthorized"]),
        gaps(&["done-when-decision"]),
        gaps(&["production-effects-undeclared"]),
        gaps(&["evidence-plan", "production-effects-undeclared"]),
        gaps(&["callers-required", "production-effects-undeclared"]),
        gaps(&["evidence-plan", "unheard-of"]),
        gaps(&["draft-stale", "unheard-of"]),
        findings("open questions: record a decision"),
        findings("ambiguous Foreman sections"),
        findings("performance-graph: x"),
        beside("evidence-plan", "unheard of"),
        json!({}),
    ];
    let designed = vec![
        gaps(&["design-needed-existing"]),
        gaps(&["evidence-plan", "visual-scenario-missing"]),
        beside("design-needed", "missing Foreman"),
    ];
    let cases = [
        (deferred, None),
        (decided, Some("needs_decision")),
        (designed, Some("ui_qa_required")),
    ];
    let cases = cases
        .into_iter()
        .flat_map(|(refusals, alert)| refusals.into_iter().map(move |refusal| (refusal, alert)));
    for (refusal, alert) in cases {
        let name = refusal.to_string();
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        world.facts().preview_refusals = [refusal].into();
        let revision = issue_revision(&world);
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), [JudgeRole::Drafter], "{name}");
        assert_eq!(world.alerts(), Vec::from_iter(alert), "{name}");
        let (state, held) = if alert.is_some() {
            (WorkState::Failed, vec![json!("preview_refused")])
        } else {
            (WorkState::Active, vec![])
        };
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(state),
            "{name}"
        );
        assert_eq!(hold_reasons(), held, "{name}");

        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        let applied = usize::from(alert.is_none());
        assert_eq!(live_applies(&world), applied, "{name}");
        assert_eq!(world.wakes(), 1 + 2 * applied, "{name}");
    }
}

#[test]
fn an_issue_that_changed_before_its_preview_is_drafted_again() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    let old = issue_revision(&world);
    let facts = Arc::clone(&world.facts);
    let edited = Mutex::new(false);
    world.answer(move |request| {
        if request.role == JudgeRole::Verifier {
            return Ok(pass_verdict());
        }
        if !std::mem::replace(&mut *edited.lock().unwrap(), true) {
            let mut facts = facts.lock().unwrap();
            let body = &mut facts.issues.get_mut(&ISSUE).unwrap()["body"];
            *body = json!(format!("{}\nedited", body.as_str().unwrap()));
        }
        Ok(json!({"draft_markdown": DRAFT}))
    });
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(roles(&world), [JudgeRole::Drafter]);
    assert_eq!(work_state(&world, &engine, &old), Some(WorkState::Active));
    let new = issue_revision(&world);
    world.pass(&engine).unwrap();
    assert_eq!(work_state(&world, &engine, &new), Some(WorkState::Done));
    assert!(world.alerts().is_empty());
}

#[test]
fn an_investigation_gets_one_revision_with_its_question() {
    use JudgeRole::{Drafter, Verifier};
    let question = "Where is the founder callback registered, and by which founder caller: a or b?";
    let asking = format!("{DRAFT}\n## Open questions\n\n- Investigation: {question}\n");
    let clean = DRAFT.to_owned();
    let flags = json!({"investigation_questions": true, "questions": [question]});
    let asked_on_pass = verdict(flags.clone());
    let mut asked_on_revise = asked_on_pass.clone();
    asked_on_revise["verdict"] = json!("revise");
    asked_on_revise["findings"] = json!([{"quote": "q", "evidence": "e", "correction": "c"}]);
    for (name, drafts, verdicts, asked, findings) in [
        (
            "from the draft",
            vec![asking.clone(), clean.clone()],
            vec![pass_verdict()],
            vec![Drafter, Drafter, Verifier],
            vec![question],
        ),
        (
            "from the draft, unresolved",
            vec![asking],
            vec![pass_verdict()],
            vec![Drafter, Drafter],
            vec![question],
        ),
        (
            "from a pass",
            vec![clean.clone()],
            vec![asked_on_pass.clone(), pass_verdict()],
            vec![Drafter, Verifier, Drafter, Verifier],
            vec![question],
        ),
        (
            "from a revise",
            vec![clean.clone()],
            vec![asked_on_revise, pass_verdict()],
            vec![Drafter, Verifier, Drafter, Verifier],
            vec!["e", question],
        ),
        (
            "from a pass, unresolved",
            vec![clean],
            vec![asked_on_pass],
            vec![Drafter, Verifier, Drafter, Verifier],
            vec![question],
        ),
    ] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        scripted(&world, drafts, verdicts);
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        let held = hold_reasons();
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), asked, "{name}");
        let judged = world.judge.asked.lock().unwrap();
        let revision = judged.iter().find(|(_, c)| !c["correction"].is_null());
        let passed: Vec<_> = revision.unwrap().1["correction"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| finding["evidence"].clone())
            .collect();
        assert_eq!(passed, findings, "{name}");
        if name.ends_with("unresolved") {
            assert_eq!(held, ["investigation_questions"], "{name}");
            assert_eq!(world.alerts(), ["needs_decision"], "{name}");
            assert_eq!(live_applies(&world), 0, "{name}");
        } else {
            assert_eq!(held, Vec::<Value>::new(), "{name}");
            assert_eq!(live_applies(&world), 1, "{name}");
        }
    }
}

#[test]
fn lint_repairs_and_refine_rounds_default_to_two_and_end_at_four() {
    let budgets = World::new().config().budgets;
    assert_eq!(
        (budgets.max_lint_repairs, budgets.max_refine_rounds),
        (2, 2)
    );
    for (key, value, valid) in [
        ("max_lint_repairs", 0, true),
        ("max_lint_repairs", 4, true),
        ("max_lint_repairs", 5, false),
        ("max_refine_rounds", 0, false),
        ("max_refine_rounds", 1, true),
        ("max_refine_rounds", 4, true),
        ("max_refine_rounds", 5, false),
    ] {
        let mut world = World::new();
        world.budgets[key] = json!(value);
        assert_eq!(world.config().validate().is_ok(), valid, "{key} {value}");
    }
}

#[test]
fn a_fallback_judge_obeys_the_rules_of_the_judge() {
    assert_eq!(World::new().config().fallback_judge, None);
    for (fallback, valid) in [
        (json!({"harness": "codex", "model": "gpt-6.3-astra"}), true),
        (
            json!({"harness": "claude", "model": "opus", "effort": "high", "command": "/opt/claude"}),
            true,
        ),
        (
            json!({"harness": "claude", "model": "opus", "command": "claude"}),
            false,
        ),
        (
            json!({"harness": "claude", "model": "opus", "effort": "unheard-of"}),
            false,
        ),
        (
            json!({"harness": "claude", "model": "gpt-6.3-astra"}),
            false,
        ),
        (json!({"harness": "agy", "model": "gemini"}), false),
        (
            json!({"harness": "claude", "model": "opus", "user": "other"}),
            false,
        ),
    ] {
        let mut world = World::new();
        world.fallback = fallback.clone();
        let config: Result<CoordinatorConfig, _> = serde_json::from_value(world.config_value());
        let accepted = config.is_ok_and(|config| config.validate().is_ok());
        assert_eq!(accepted, valid, "{fallback}");
    }
}

fn store_work(world: &World, engine: &Engine, state: WorkState, payload: String) {
    let work = Work {
        key: format!("refine:{ISSUE}:{}", issue_revision(world)),
        issue: ISSUE,
        state,
        payload,
    };
    let stored = engine.state().settle_work([work], None, NOW);
    world.rt.block_on(stored).unwrap();
}

fn payload(world: &World, engine: &Engine, revision: &str) -> Value {
    let key = format!("refine:{ISSUE}:{revision}");
    let work = world.rt.block_on(engine.state().work(&key)).unwrap();
    serde_json::from_str(&work.unwrap().payload).unwrap()
}

type Fault = fn() -> Result<Value, JudgeError>;

const FAULTS: [(&str, Fault); 3] = [
    ("timed_out", || Err(JudgeError::TimedOut)),
    ("unavailable", || {
        Err(JudgeError::Unavailable("fixture".into()))
    }),
    ("invalid_answer", || Ok(json!({"unusable": true}))),
];

/// Answers as usual, but the jobs of `role` fail `failures` times.
fn failing(world: &World, role: JudgeRole, fault: Fault, failures: usize) {
    let left = Mutex::new(failures);
    world.answer(move |request| {
        let mut left = left.lock().unwrap();
        if request.role == role && *left > 0 {
            *left -= 1;
            return fault();
        }
        Ok(match request.role {
            JudgeRole::Drafter => json!({"draft_markdown": DRAFT}),
            _ => pass_verdict(),
        })
    });
}

#[test]
fn a_judge_fault_is_retried_after_growing_waits_and_across_restarts() {
    let [timed_out, unavailable, invalid_answer] = FAULTS;
    for (role, phase, wakes, (code, fault), failures) in [
        (JudgeRole::Drafter, "drafter", 1, timed_out, 4),
        (JudgeRole::Drafter, "drafter", 1, unavailable, 3),
        (JudgeRole::Verifier, "verifier", 2, invalid_answer, 3),
    ] {
        let name = format!("{phase} {code} {failures}");
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(12);
        world.facts().candidates = vec![ISSUE];
        failing(&world, role, fault, failures);
        let revision = issue_revision(&world);
        let mut engine = world.started();
        let mut now = NOW;
        for (index, delay) in [300, 1_800, 7_200].into_iter().enumerate() {
            let retry = index + 1;
            world.pass(&engine).unwrap();
            assert_eq!(world.wakes(), retry * wakes, "{name}");
            let scheduled = json!({
                "v": 1, "lint_repairs": 0, "phase": phase, "retry_count": retry,
                "retry_after": now + delay, "last_error_code": code, "base_sha": MAIN,
            });
            assert_eq!(payload(&world, &engine, &revision), scheduled, "{name}");

            world.clock.advance(delay - 1);
            engine = world.restart(engine);
            let briefs = world.facts().count("refine.brief");
            world.pass(&engine).unwrap();
            assert_eq!(world.wakes(), retry * wakes, "{name}");
            assert_eq!(world.facts().count("refine.brief"), briefs, "{name}");
            assert_eq!(payload(&world, &engine, &revision), scheduled, "{name}");
            assert!(world.alerts().is_empty(), "{name}");
            world.clock.advance(1);
            now += delay;
        }
        world.pass(&engine).unwrap();
        let (state, alerts) = if failures == 3 {
            (WorkState::Done, &[][..])
        } else {
            (WorkState::Failed, &["needs_decision"][..])
        };
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(state),
            "{name}"
        );
        assert_eq!(world.alerts(), alerts, "{name}");
        let spent = world.wakes();
        world.clock.advance(86_400);
        world.facts().batch.clear();
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), spent, "{name}");
    }
}

#[test]
fn a_retry_keeps_its_count_when_it_is_cut_off_and_its_repairs() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.facts().preview_refusals = [gaps(&["evidence-plan"])].into();
    let wake = Mutex::new(0);
    world.answer(move |request| {
        let mut wake = wake.lock().unwrap();
        *wake += 1;
        match (*wake, request.role) {
            (2, _) => Err(JudgeError::TimedOut),
            (3, _) => Err(JudgeError::Stopped),
            (_, JudgeRole::Drafter) => Ok(json!({"draft_markdown": DRAFT})),
            _ => Ok(pass_verdict()),
        }
    });
    let revision = issue_revision(&world);
    let engine = world.started();
    world.pass(&engine).unwrap();
    let scheduled = payload(&world, &engine, &revision);
    assert_eq!(scheduled["lint_repairs"], 1);
    assert_eq!(scheduled["retry_count"], 1);

    world.clock.advance(300);
    world.pass(&engine).unwrap();
    let cut_off = json!({
        "v": 1, "lint_repairs": 1, "retry_count": 1, "last_error_code": "timed_out",
    });
    assert_eq!(payload(&world, &engine, &revision), cut_off);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(world.wakes(), 5);
    assert_eq!(live_applies(&world), 1);
}

#[test]
fn a_due_retry_reads_the_current_revision_base_and_episode() {
    const MOVED: &str = "2222222222222222222222222222222222222222";
    for change in ["revision", "base", "episode"] {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        set_admission_active(&world);
        world.facts().episode["expires_at"] = json!(NOW + 9_000);
        world.facts().candidates = vec![ISSUE];
        failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1);
        let old = issue_revision(&world);
        let engine = world.started();
        world.pass(&engine).unwrap();
        let scheduled = payload(&world, &engine, &old);
        match change {
            "revision" => edit_issue_body(&world, "edited"),
            "base" => world.facts().main = MOVED.into(),
            _ => world.facts().episode["active"] = json!(false),
        }
        if change != "revision" {
            world.clock.advance(300);
        }
        world.pass(&engine).unwrap();
        if change == "episode" {
            assert_eq!(world.wakes(), 1);
            assert_eq!(payload(&world, &engine, &old), scheduled);
            assert_eq!(world.alerts(), ["needs_decision"]);
            world.facts().episode["active"] = json!(true);
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), 3, "{change}");
        assert_eq!(live_applies(&world), 1, "{change}");
        let commit = if change == "base" { MOVED } else { MAIN };
        let asked = world.judge.asked.lock().unwrap();
        for (_, context) in &asked[1..] {
            assert_eq!(context["main"], commit, "{change}");
        }
    }
}

#[test]
fn the_fallback_judge_takes_the_last_round_and_an_unfit_primary() {
    use JudgeProfile::{Fallback, Primary};
    let revise = || {
        let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
        verdict(json!({"verdict": "revise", "findings": [finding]}))
    };
    let fallback = json!({"harness": "codex", "model": "gpt-6.3-astra"});
    for (rounds, configured, expected) in [
        (2, true, vec![Primary, Primary, Fallback, Fallback]),
        (2, false, vec![Primary; 4]),
        (1, true, vec![Fallback, Fallback]),
        (
            3,
            true,
            vec![Primary, Primary, Primary, Primary, Fallback, Fallback],
        ),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.budgets["max_refine_rounds"] = json!(rounds);
        if configured {
            world.fallback = fallback.clone();
        }
        world.facts().candidates = vec![ISSUE];
        scripted(&world, vec![DRAFT.to_owned()], vec![revise()]);
        let engine = world.started();
        world.pass(&engine).unwrap();
        let profiles = world.judge.profiles.lock().unwrap();
        assert_eq!(*profiles, expected, "{rounds} {configured}");
    }
    for (rounds, profile) in [(1, Fallback), (2, Primary)] {
        let mut world = World::new();
        world.budgets["max_refine_rounds"] = json!(rounds);
        world.fallback = fallback.clone();
        world.facts().candidates = vec![ISSUE];
        world.facts().preview_refusals = [gaps(&["evidence-plan"])].into();
        let engine = world.started();
        world.pass(&engine).unwrap();
        let profiles = world.judge.profiles.lock().unwrap();
        assert_eq!(*profiles, [profile; 3], "{rounds}");
    }
    for ((code, fault), retried) in FAULTS.into_iter().zip([Fallback, Primary, Fallback]) {
        let mut world = World::new();
        world.fallback = fallback.clone();
        world.facts().candidates = vec![ISSUE];
        failing(&world, JudgeRole::Drafter, fault, 1);
        let engine = world.started();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        world.clock.advance(300);
        world.pass(&engine).unwrap();
        let profiles = world.judge.profiles.lock().unwrap();
        assert_eq!(*profiles, [Primary, retried, retried], "{code}");
        assert_eq!(live_applies(&world), 1, "{code}");
    }
}

#[test]
fn repeated_drafts_leave_wakes_for_the_verifier_and_a_stopped_lane() {
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let revise = verdict(json!({"verdict": "revise", "findings": [finding]}));
    for (step, first_wakes) in [("repair", 1), ("revision", 2), ("retry", 1)] {
        for left in [2, 3] {
            let name = format!("{step} with {left} left");
            let mut world = World::new();
            world.budgets["max_wakes_per_issue"] = json!(first_wakes + left);
            world.facts().candidates = vec![ISSUE];
            match step {
                "repair" => {
                    world.facts().preview_refusals = [gaps(&["evidence-plan"])].into();
                }
                "revision" => scripted(
                    &world,
                    vec![DRAFT.to_owned()],
                    vec![revise.clone(), pass_verdict()],
                ),
                _ => failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1),
            }
            let revision = issue_revision(&world);
            let engine = world.started();
            world.pass(&engine).unwrap();
            world.clock.advance(300);
            world.pass(&engine).unwrap();
            let engine = world.restart(engine);
            world.pass(&engine).unwrap();
            let (state, wakes, alerts) = if left == 3 {
                (WorkState::Done, first_wakes + 2, &[][..])
            } else {
                (WorkState::Failed, first_wakes, &["budget_exhausted"][..])
            };
            assert_eq!(
                work_state(&world, &engine, &revision),
                Some(state),
                "{name}"
            );
            assert_eq!(world.wakes(), wakes, "{name}");
            assert_eq!(world.alerts(), alerts, "{name}");
        }
    }
}

#[test]
fn a_due_retry_waits_for_the_next_day_if_the_daily_wakes_are_used_up() {
    let mut world = World::new();
    world.budgets["max_daily_wakes"] = json!(1);
    world.facts().candidates = vec![ISSUE];
    failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1);
    let revision = issue_revision(&world);
    let engine = world.started();
    world.pass(&engine).unwrap();
    let scheduled = payload(&world, &engine, &revision);
    world.clock.advance(300);
    for _ in 0..2 {
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 1);
        assert_eq!(payload(&world, &engine, &revision), scheduled);
        assert_eq!(world.alerts(), ["budget_exhausted"]);
    }
    world.clock.advance(86_400);
    world.pass(&engine).unwrap();
    assert_eq!(world.wakes(), 2);
    let state = work_state(&world, &engine, &revision);
    assert_eq!(state, Some(WorkState::Active));
}

#[test]
fn an_issue_that_changed_during_verification_keeps_its_text() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    let facts = Arc::clone(&world.facts);
    world.answer(move |request| {
        if request.role == JudgeRole::Drafter {
            return Ok(json!({"draft_markdown": DRAFT}));
        }
        facts.lock().unwrap().issues.get_mut(&ISSUE).unwrap()["body"] = json!("edited");
        Ok(pass_verdict())
    });
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().issues[&ISSUE]["body"], "edited");
    assert_eq!(world.facts().launches(), 0);
}

#[test]
fn a_verified_draft_survives_a_crash_before_its_apply() {
    for corrupt in [false, true] {
        let world = World::new();
        world.facts().candidates = vec![ISSUE];
        let engine = world.started();
        let body = world.facts().issues[&ISSUE]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        let revision = foreman_contract::sha256::sha256_hex(body.as_bytes());
        let payload = json!({
            "markdown": if corrupt { format!("{DRAFT} ") } else { DRAFT.to_owned() },
            "sha256": foreman_contract::sha256::sha256_hex(DRAFT.as_bytes()),
            "revision": revision,
        });
        let work = foreman_coordinatord::state::Work {
            key: format!("refine:{ISSUE}:{revision}"),
            issue: ISSUE,
            state: foreman_coordinatord::state::WorkState::Verified,
            payload: payload.to_string(),
        };
        let stored = engine.state().settle_work([work], None, NOW);
        world.rt.block_on(stored).unwrap();
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 0);
        assert_eq!(world.facts().count("refine.apply"), usize::from(!corrupt));
        assert_eq!(world.alerts().is_empty(), !corrupt);
    }
}

#[test]
fn an_unsafe_host_or_goal_never_starts() {
    for (name, break_it) in [
        (
            "no PR-only mode",
            (|world| {
                world.facts().pr_only = json!({});
            }) as fn(&World),
        ),
        ("relay not confirmed", |world| {
            world.facts().pr_only =
                json!({"disable_auto_merge": true, "relay_policy_error": "no relay"});
        }),
        ("relay state missing", |world| {
            world.facts().pr_only = json!({"disable_auto_merge": true});
        }),
        ("one model family", |world| {
            world.facts().implementer_model = "gpt-6-sol".into();
        }),
        ("unknown model", |world| {
            world.facts().implementer_model = "mystery".into();
        }),
        ("unbounded reviews", |world| {
            world.facts().reviewer = json!({"model": "gpt-6.3-astra"});
        }),
        ("too many reviews", |world| {
            world.facts().reviewer = json!({"model": "gpt-6.3-astra", "pr_job_allowance": 5});
        }),
        ("too few reviews for a workflow change", |world| {
            world.facts().reviewer["pr_job_allowance"] = json!(2);
            world.facts().reviewer["workflow_panel_tracks"] = json!(3);
        }),
        ("interlock", |world| {
            std::fs::write(world.config().interlock(), "").unwrap();
        }),
    ] {
        let world = World::new();
        assert!(!refused(&world), "{name}");
        break_it(&world);
        assert!(refused(&world), "{name}");
    }
    for tracks in [0, 4] {
        let world = World::new();
        world.facts().reviewer["workflow_panel_tracks"] = json!(tracks);
        assert!(!refused(&world), "{tracks} workflow reviews");
    }

    let valid = json!({
        "version": 1, "select": {"all": [{"type": "Bug"}]},
        "case_ids": ["a_case"], "allowed_issues": [1],
    });
    let accepts = |goal: &Value| GoalPolicy::from_json(goal.to_string().as_bytes()).is_ok();
    assert!(accepts(&valid));
    let url = json!("http://localhost/x");
    for (key, value) in [
        ("select", json!({"type": "Bug"})),
        ("version", json!(2)),
        ("select", json!({"all": [{"under": 3}]})),
        ("select", json!({"all": [{"not": {"type": "Bug"}}]})),
        ("case_ids", json!(["Bad Case"])),
        ("case_ids", json!([])),
        ("case_ids", json!(null)),
        ("allowed_issues", json!(null)),
        ("allowed_issues", json!([])),
        ("extra", json!(true)),
    ] {
        let mut goal = valid.clone();
        goal[key] = value;
        assert!(!accepts(&goal), "{goal}");
        if key == "allowed_issues" {
            goal["admission_check_url"] = url.clone();
            assert!(accepts(&goal), "{goal}");
        }
    }
}

#[test]
fn losing_pr_only_mode_stops_admissions() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.facts().pr_only = json!({"disable_auto_merge": true, "relay_policy_error": "gone"});
    assert!(world.pass(&engine).is_err());
    assert_eq!(world.facts().launches(), 0);
    assert_eq!(world.alerts(), ["circuit_breaker"]);
}

#[test]
fn only_an_allowed_active_backend_case_launches() {
    type Setup = fn(&mut World);
    let cases: [(&str, Setup, usize, &[&str]); 9] = [
        ("allowed", |_| {}, 1, &[]),
        (
            "acceptance input",
            |world| {
                world.facts().refined("e2e/seed-display.json");
            },
            0,
            &["ui_qa_required"],
        ),
        (
            "migration",
            |world| {
                world.facts().refined("db/migrations/2.sql");
            },
            0,
            &["needs_decision"],
        ),
        (
            "issue not allowed",
            |world| {
                world.goal["allowed_issues"] = json!([1]);
            },
            0,
            &["needs_decision"],
        ),
        (
            "unknown case",
            |world| {
                world.goal["case_ids"] = json!(["another_case"]);
            },
            0,
            &["needs_decision"],
        ),
        (
            "title without a case",
            |world| {
                let mut facts = world.facts();
                facts.issues.get_mut(&ISSUE).unwrap()["title"] = json!("Rewrite the engine");
            },
            0,
            &["needs_decision"],
        ),
        (
            "withdrawn episode",
            |world| {
                world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
                world.facts().episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": false, "expires_at": NOW + 60});
            },
            0,
            &["needs_decision"],
        ),
        (
            "stale episode",
            |world| {
                world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
                world.facts().episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": true, "expires_at": NOW});
            },
            0,
            &["needs_decision"],
        ),
        (
            "confirmed episode",
            |world| {
                world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
                world.facts().episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": true, "expires_at": NOW + 60});
            },
            1,
            &[],
        ),
    ];
    for (name, setup, launches, alerts) in cases {
        let mut world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        setup(&mut world);
        let engine = world.started();
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), launches, "{name}");
        assert_eq!(world.alerts(), alerts, "{name}");
        assert_eq!(world.wakes(), 0, "{name}");
    }
}

#[test]
fn a_launch_without_an_answer_is_looked_up_and_never_repeated() {
    for (behaviour, repeated_after_settling) in
        [(Launch::StartsSilently, false), (Launch::Vanishes, true)]
    {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        world.facts().launch = behaviour;
        let engine = world.started();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        for _ in 0..3 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.facts().launches(), 1);
        let job = world
            .rt
            .block_on(engine.state().open_lane())
            .unwrap()
            .unwrap();
        assert_eq!(job.attempt_id.is_some(), !repeated_after_settling);

        world.clock.advance(601);
        world.pass(&engine).unwrap();
        assert_eq!(
            world.facts().launches(),
            1 + usize::from(repeated_after_settling)
        );
    }
}

#[test]
fn one_lane_and_one_review_run_at_once_and_every_budget_ends() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    world.facts().review("other-1", "running");
    world.facts().review("other-2", "running");
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 0, "two reviews already run");

    world.facts().reviews.pop();
    world.pass(&engine).unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(
        world.facts().launches(),
        1,
        "one review may run beside the lane"
    );

    for round in 0..4 {
        world.facts().review(&format!("r{round}"), "completed");
    }
    let lane = world.facts().lanes.len() - 1;
    world.facts().lanes[lane]["pr_number"] = json!(PR);
    world.facts().open_pull();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().lanes[lane]["state"], "exited");
    assert_eq!(world.alerts(), ["budget_exhausted"]);
}

#[test]
fn a_lane_ends_at_its_wall_clock_and_an_issue_at_its_attempts() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    for attempt in 1..=2 {
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), attempt);
        world.clock.advance(3601);
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().count("stop"), attempt);
    }
    world.pass(&engine).unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 2);
    let exhausted = world
        .alerts()
        .iter()
        .filter(|s| *s == "budget_exhausted")
        .count();
    assert_eq!(exhausted, 3);
    assert_eq!(open_holds(&world, &engine), 1);
}

#[test]
fn wakes_end_at_their_caps() {
    for (cap, wakes, state) in [
        ("max_daily_wakes", 1, WorkState::Active),
        ("max_wakes_per_issue", 0, WorkState::Failed),
    ] {
        let mut world = World::new();
        world.budgets[cap] = json!(1);
        world.facts().candidates = vec![ISSUE];
        let revision = issue_revision(&world);
        let engine = world.started();
        for _ in 0..3 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), wakes, "{cap}");
        assert_eq!(world.alerts(), ["budget_exhausted"], "{cap}");
        assert_eq!(live_applies(&world), 0);
        assert_eq!(work_state(&world, &engine, &revision), Some(state), "{cap}");
        assert_eq!(open_holds(&world, &engine), 1, "{cap}");
    }
}

#[test]
fn a_refinement_starts_only_with_room_for_its_verification_and_a_stopped_lane() {
    for (budget, wakes, state, alerts) in [
        (1, 0, WorkState::Failed, &["budget_exhausted"][..]),
        (2, 0, WorkState::Failed, &["budget_exhausted"][..]),
        (3, 2, WorkState::Done, &[][..]),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(budget);
        world.facts().candidates = vec![ISSUE];
        let revision = issue_revision(&world);
        let engine = world.started();
        for _ in 0..2 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), wakes, "{budget}");
        let settled = work_state(&world, &engine, &revision);
        assert_eq!(settled, Some(state), "{budget}");
        assert_eq!(world.alerts(), alerts, "{budget}");
    }
}

/// Ends the UTC day and restarts the daemon.
fn next_day(world: &World, engine: Engine) -> Engine {
    world.clock.advance(86_400);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    engine
}

#[test]
fn a_draft_waits_for_the_next_day_with_its_next_job() {
    use JudgeRole::{Drafter, Verifier};
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let revise = verdict(json!({"verdict": "revise", "findings": [finding]}));
    for (name, budget, asked) in [
        (
            "verification after a fault",
            5,
            vec![Drafter, Drafter, Verifier],
        ),
        ("repair", 5, vec![Drafter, Drafter, Verifier]),
        ("revision", 5, vec![Drafter, Verifier, Drafter, Verifier]),
    ] {
        let mut world = World::new();
        world.budgets["max_daily_wakes"] = json!(1);
        world.budgets["max_wakes_per_issue"] = json!(budget);
        world.fallback = json!({"harness": "codex", "model": "gpt-6.3-astra"});
        world.facts().candidates = vec![ISSUE];
        match name {
            "repair" => world.facts().preview_refusals = [gaps(&["evidence-plan"])].into(),
            "revision" => scripted(
                &world,
                vec![DRAFT.to_owned()],
                vec![revise.clone(), pass_verdict()],
            ),
            _ => failing(&world, Drafter, FAULTS[0].1, 1),
        }
        let revision = issue_revision(&world);
        let mut engine = world.started();
        world.pass(&engine).unwrap();
        for day in 1..asked.len() {
            assert_eq!(world.wakes(), day, "{name}");
            assert_eq!(
                work_state(&world, &engine, &revision),
                Some(WorkState::Active),
                "{name}"
            );
            let before = payload(&world, &engine, &revision);
            if day == 1 && name == "repair" {
                assert_eq!(before["lint_repairs"], 0, "a refused repair is not paid");
                assert_eq!(before["pending"]["next"]["job"], "repair");
            }
            world.pass(&engine).unwrap();
            assert_eq!(payload(&world, &engine, &revision), before, "{name}");
            engine = next_day(&world, engine);
        }
        assert_eq!(roles(&world), asked, "{name}");
        assert_eq!(live_applies(&world), 1, "{name}");
        assert!(
            world
                .alerts()
                .iter()
                .all(|alert| alert == "budget_exhausted")
        );
        let judged = world.judge.asked.lock().unwrap();
        assert_eq!(judged.last().unwrap().1["draft_markdown"], DRAFT, "{name}");
        let corrections = judged.iter().filter(|(_, c)| !c["correction"].is_null());
        let corrected = usize::from(name == "repair" || name == "revision");
        assert_eq!(corrections.count(), corrected, "{name}");
        let last = *world.judge.profiles.lock().unwrap().last().unwrap();
        let repaired = name == "repair";
        assert_eq!(last == JudgeProfile::Primary, repaired, "{name}");
    }
}

#[test]
fn a_deferred_job_obeys_the_caps_of_the_restarted_daemon() {
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    let findings = json!([finding]);
    let job = |job: &str| json!({"job": job, "findings": findings});
    for (next, round, paid, lowered, held) in [
        (
            job("repair"),
            1,
            0,
            "max_lint_repairs",
            Some("lint_repairs_exhausted"),
        ),
        (
            job("repair"),
            2,
            0,
            "max_refine_rounds",
            Some("revisions_exhausted"),
        ),
        (
            job("revise"),
            1,
            0,
            "max_refine_rounds",
            Some("revisions_exhausted"),
        ),
        (
            job("revise"),
            1,
            1,
            "max_lint_repairs",
            Some("lint_repairs_exhausted"),
        ),
        (
            job("investigate"),
            1,
            0,
            "max_refine_rounds",
            Some("investigation_questions"),
        ),
        (job("revise"), 1, 0, "max_lint_repairs", None),
        (json!({"job": "verify"}), 2, 2, "max_lint_repairs", None),
        (json!({"job": "verify"}), 2, 2, "max_refine_rounds", None),
    ] {
        let name = format!("{next} in round {round} with {paid} paid and a lower {lowered}");
        let mut world = World::new();
        world.facts().candidates = vec![ISSUE];
        let revision = issue_revision(&world);
        let engine = world.started();
        let row = json!({"v": 1, "lint_repairs": paid, "retry_count": 0, "pending": {
            "markdown": DRAFT, "sha256": foreman_contract::sha256::sha256_hex(DRAFT.as_bytes()),
            "base_sha": MAIN, "draft_round": round, "next": next,
        }});
        store_work(&world, &engine, WorkState::Active, row.to_string());
        world.budgets[lowered] = json!(u32::from(lowered == "max_refine_rounds"));
        let engine = world.restart(engine);
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(hold_reasons(), Vec::from_iter(held), "{name}");
        let is_held = held.is_some();
        let state = if is_held {
            WorkState::Failed
        } else {
            WorkState::Done
        };
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(state),
            "{name}"
        );
        assert_eq!(live_applies(&world), usize::from(!is_held), "{name}");
        assert_eq!(world.wakes() == 0, is_held, "{name}");
        assert_eq!(world.alerts().len(), usize::from(is_held), "{name}");
    }
}

#[test]
fn a_waiting_draft_is_dropped_if_its_base_or_its_text_changed() {
    use JudgeRole::{Drafter, Verifier};
    const MOVED: &str = "2222222222222222222222222222222222222222";
    for change in ["base", "text", "cut off"] {
        let mut world = World::new();
        world.budgets["max_daily_wakes"] = json!(1);
        world.facts().candidates = vec![ISSUE];
        let revision = issue_revision(&world);
        let engine = world.started();
        world.pass(&engine).unwrap();
        let mut stored = payload(&world, &engine, &revision);
        assert_eq!(stored["pending"]["markdown"], DRAFT, "{change}");
        let mut asked = vec![Drafter, Drafter, Verifier];
        match change {
            "base" => world.facts().main = MOVED.into(),
            "text" => {
                stored["pending"]["markdown"] = json!(format!("{DRAFT} "));
                store_work(&world, &engine, WorkState::Active, stored.to_string());
            }
            _ => {
                let stops = Mutex::new(true);
                world.answer(move |request| {
                    if std::mem::take(&mut *stops.lock().unwrap()) {
                        return Err(JudgeError::Stopped);
                    }
                    Ok(match request.role {
                        Drafter => json!({"draft_markdown": DRAFT}),
                        _ => pass_verdict(),
                    })
                });
                asked.insert(1, Verifier);
            }
        }
        let mut engine = engine;
        for _ in 1..asked.len() {
            engine = next_day(&world, engine);
        }
        assert_eq!(roles(&world), asked, "{change}");
        assert_eq!(live_applies(&world), 1, "{change}");
        if change == "base" {
            let judged = world.judge.asked.lock().unwrap();
            assert!(judged[1..].iter().all(|(_, c)| c["main"] == MOVED));
        }
    }
}

fn revise() -> Value {
    let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
    verdict(json!({"verdict": "revise", "findings": [finding]}))
}

/// Revises the first draft. Later, `followup` answers a resumed verifier and `full` a cold one.
fn corrected(world: &World, followup: Fault, full: Value) {
    let first = Mutex::new(true);
    world.answer(move |request| match request.role {
        JudgeRole::Drafter => Ok(json!({"draft_markdown": DRAFT})),
        _ if request.resume_session_id.is_some() => followup(),
        _ if std::mem::take(&mut *first.lock().unwrap()) => Ok(revise()),
        _ => Ok(full.clone()),
    });
}

/// The session that each verifier job continued.
fn resumed_verifiers(world: &World) -> Vec<Option<String>> {
    let resumed = world.judge.resumed.lock().unwrap();
    let jobs = roles(world).into_iter().zip(resumed.iter().cloned());
    jobs.filter(|(role, session)| {
        assert!(*role == JudgeRole::Verifier || session.is_none());
        *role == JudgeRole::Verifier
    })
    .map(|(_, session)| session)
    .collect()
}

#[test]
fn a_corrected_draft_is_verified_in_the_session_of_its_first_verification() {
    let session = || Some("Verifier-session".to_owned());
    let pass: Fault = || Ok(pass_verdict());
    let gated: Fault = || Ok(verdict(json!({"touches": ["web/app/page.tsx"]})));
    let refused: Fault = || Err(JudgeError::ResumeFailed("fixture".into()));
    let continued: Session = |request| {
        let resumed = request.resume_session_id.clone();
        resumed.or_else(|| Some(format!("{:?}-session", request.role)))
    };
    let first_only: Session = |request| match request.resume_session_id {
        Some(_) => None,
        None => Some("Verifier-session".into()),
    };
    let replaced: Session = |request| match request.resume_session_id {
        Some(_) => Some("another".into()),
        None => Some("Verifier-session".into()),
    };
    for (name, followup, answers, sessions, held) in [
        ("same session", pass, continued, vec![None, session()], None),
        ("repaired", pass, continued, vec![None, session()], None),
        (
            "gated touch",
            gated,
            continued,
            vec![None, session()],
            Some("gated_touches"),
        ),
        (
            "missing session",
            pass,
            first_only,
            vec![None, session(), None],
            Some("revisions_exhausted"),
        ),
        (
            "another session",
            pass,
            replaced,
            vec![None, session(), None],
            Some("revisions_exhausted"),
        ),
        (
            "refused",
            refused,
            continued,
            vec![None, session(), None],
            Some("revisions_exhausted"),
        ),
        (
            "never named",
            pass,
            |_| None,
            vec![None, None],
            Some("revisions_exhausted"),
        ),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.facts().candidates = vec![ISSUE];
        if name == "repaired" {
            let accepted = json!({"action": "applied"});
            world.facts().preview_refusals = [accepted, gaps(&["evidence-plan"])].into();
        }
        corrected(&world, followup, revise());
        *world.judge.session.lock().unwrap() = answers;
        let engine = world.started();
        record_logs();
        world.pass(&engine).unwrap();
        assert_eq!(resumed_verifiers(&world), sessions, "{name}");
        assert_eq!(hold_reasons(), Vec::from_iter(held), "{name}");
        assert_eq!(live_applies(&world), usize::from(held.is_none()), "{name}");
        let resumed = world.judge.resumed.lock().unwrap();
        for ((_, context), session) in world.judge.asked.lock().unwrap().iter().zip(&*resumed) {
            let findings = session.as_ref().map(|_| revise()["findings"].clone());
            assert_eq!(context.get("prior_findings"), findings.as_ref(), "{name}");
            assert_eq!(context.get("brief").is_none(), session.is_some(), "{name}");
        }
    }
}

#[test]
fn a_verifier_session_ends_with_the_facts_that_it_was_bound_to() {
    for change in ["profile", "harness", "model"] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.facts().candidates = vec![ISSUE];
        if change == "profile" {
            world.fallback = json!({"harness": "claude", "model": "opus"});
        }
        let (model, verified) = (Arc::clone(&world.judge.model), Mutex::new(false));
        world.answer(move |request| {
            let mut verified = verified.lock().unwrap();
            if request.role == JudgeRole::Verifier {
                let is_first = !std::mem::replace(&mut *verified, true);
                return Ok(if is_first { revise() } else { pass_verdict() });
            }
            match change {
                "harness" if *verified => model.lock().unwrap().harness = HarnessKind::Codex,
                "model" if *verified => model.lock().unwrap().model = "sonnet".into(),
                _ => {}
            }
            Ok(json!({"draft_markdown": DRAFT}))
        });
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(resumed_verifiers(&world), [None, None], "{change}");
        assert_eq!(live_applies(&world), 1, "{change}");
    }
    for change in ["day", "base", "revision"] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.budgets["max_daily_wakes"] = json!(3);
        world.facts().candidates = vec![ISSUE];
        corrected(&world, || Ok(pass_verdict()), pass_verdict());
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 3, "{change}");
        match change {
            "base" => world.facts().main = "2".repeat(40),
            "revision" => edit_issue_body(&world, "edited"),
            _ => {}
        }
        world.clock.advance(86_400);
        world.pass(&engine).unwrap();
        assert_eq!(resumed_verifiers(&world), [None, None], "{change}");
        assert_eq!(live_applies(&world), 1, "{change}");
    }
}

#[test]
fn a_full_verification_after_a_failed_resume_needs_its_own_wake() {
    for (cap, limit, state, alerts) in [
        (
            "max_wakes_per_issue",
            5,
            WorkState::Failed,
            &["budget_exhausted"][..],
        ),
        ("max_wakes_per_issue", 6, WorkState::Done, &[]),
        (
            "max_daily_wakes",
            4,
            WorkState::Active,
            &["budget_exhausted"],
        ),
    ] {
        let name = format!("{cap} {limit}");
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.budgets[cap] = json!(limit);
        world.facts().candidates = vec![ISSUE];
        let refused: Fault = || Err(JudgeError::ResumeFailed("fixture".into()));
        corrected(&world, refused, pass_verdict());
        let revision = issue_revision(&world);
        let engine = world.started();
        world.pass(&engine).unwrap();
        let settled = work_state(&world, &engine, &revision);
        assert_eq!(settled, Some(state), "{name}");
        assert_eq!(world.alerts(), alerts, "{name}");
        let is_done = state == WorkState::Done;
        assert_eq!(world.wakes(), 4 + usize::from(is_done), "{name}");
        let spent = world.rt.block_on(engine.state().issue_spent(ISSUE));
        assert_eq!(spent.unwrap().0 as usize, world.wakes(), "{name}");
        let open = world.rt.block_on(engine.state().open_judges()).unwrap();
        assert!(open.is_empty(), "{name}");
        if state == WorkState::Active {
            let stored = payload(&world, &engine, &revision);
            assert_eq!(stored["pending"]["next"], json!({"job": "verify"}));
            next_day(&world, engine);
            assert_eq!(world.judge.resumed.lock().unwrap().last(), Some(&None));
            assert_eq!(live_applies(&world), 1, "{name}");
        }
    }
}

#[test]
fn other_faults_of_a_resumed_verifier_start_no_full_verification() {
    let [timed_out, unavailable, invalid_answer] = FAULTS;
    let stopped: Fault = || Err(JudgeError::Stopped);
    let still_running: Fault = || Err(JudgeError::StillRunning("fixture".into()));
    for (name, fault) in [
        timed_out,
        unavailable,
        invalid_answer,
        ("stopped", stopped),
        ("still_running", still_running),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(8);
        world.facts().candidates = vec![ISSUE];
        corrected(&world, fault, pass_verdict());
        let revision = issue_revision(&world);
        let engine = world.started();
        let ended = world.pass(&engine);
        assert_eq!(ended.is_err(), name == "still_running", "{name}");
        assert_eq!(world.wakes(), 4, "{name}");
        let stored = payload(&world, &engine, &revision);
        let is_retried = FAULTS.iter().any(|(code, _)| *code == name);
        let code = is_retried.then_some(name);
        assert_eq!(stored["last_error_code"].as_str(), code, "{name}");
        let open = world.rt.block_on(engine.state().open_judges()).unwrap();
        assert_eq!(open.len(), usize::from(name == "still_running"), "{name}");
    }
}

#[test]
fn a_stopped_lane_is_judged_once_for_each_head() {
    for (action, reason, resumes, alerts) in [
        ("resume", "fixable_in_scope", 1, &[][..]),
        ("escalate", "scope_change", 0, &["needs_decision"][..]),
        ("wait", "already_handled", 0, &[][..]),
        ("merge", "unclear", 0, &["needs_decision"][..]),
    ] {
        let world = World::new();
        let engine = handed_back(&world);
        world.facts().checks[1] = check("check", 5, "failure");
        world.facts().reconcile = vec![
            json!({"action": "wake_check_failed", "pr_number": PR, "issue": ISSUE, "failed_checks": ["check"]}),
        ];
        world.answer(move |_| Ok(json!({"action": action, "reason_code": reason})));
        for _ in 0..3 {
            world.pass(&engine).unwrap();
            let lanes = &mut world.facts().lanes;
            lanes[0]["state"] = json!("exited");
        }
        assert_eq!(world.wakes(), 1, "{action}");
        assert_eq!(world.facts().count("resume"), resumes, "{action}");
        assert_eq!(world.alerts(), alerts, "{action}");

        world.facts().pulls.get_mut(&PR).unwrap()["head"]["sha"] = json!(MAIN);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "{action}: a new head is new work");
    }
}

pub const PROOF: &str = "M4 Perf Proof";
pub const PROOF_APP: u64 = 6_432_191;

fn required_proof(timeout: u64) -> Value {
    json!({"name": PROOF, "app_id": PROOF_APP, "pending_timeout_secs": timeout})
}

fn proof(id: u64, conclusion: &str) -> Value {
    let mut proof = check(PROOF, PROOF_APP, conclusion);
    proof["id"] = json!(id);
    proof
}

fn pending_proof(id: u64) -> Value {
    json!({"id": id, "name": PROOF, "status": "in_progress", "conclusion": null, "app": {"id": PROOF_APP}})
}

fn proof_world() -> (World, Engine) {
    let mut world = World::new();
    world.extra_checks = json!([required_proof(600)]);
    let engine = handed_back(&world);
    (world, engine)
}

pub fn report_failed_check(world: &World) {
    world.facts().reconcile = vec![
        json!({"action": "wake_check_failed", "pr_number": PR, "issue": ISSUE, "failed_checks": ["stale hint"]}),
    ];
}

pub fn held(world: &World, engine: &Engine) -> bool {
    let state = world.rt.block_on(engine.state().handoff(PR, HEAD)).unwrap();
    state == Some(HandoffState::Held)
}

#[test]
fn extra_required_checks_are_pinned_bounded_and_optional() {
    let mut world = World::new();
    let mut without = world.config_value();
    without
        .as_object_mut()
        .unwrap()
        .remove("extra_required_checks");
    let config: CoordinatorConfig = serde_json::from_value(without).unwrap();
    assert!(config.extra_required_checks.is_empty());

    let with = |key: &str, value: Value| {
        let mut required = required_proof(600);
        required[key] = value;
        json!([required])
    };
    let cycling = |name: &str| json!({"name": name, "app_id": 1, "pending_timeout_secs": 1, "perf_cycles": {}});
    world.extra_checks = json!([cycling("a")]);
    let defaulted = world.config().extra_required_checks[0].perf_cycles;
    assert_eq!(defaulted.unwrap().max_cycles, 3);
    for (checks, valid) in [
        (json!([required_proof(1)]), true),
        (json!([required_proof(86_400)]), true),
        (json!([required_proof(0)]), false),
        (json!([required_proof(86_401)]), false),
        (with("app_id", json!(0)), false),
        (with("name", json!("")), false),
        (with("name", json!(" padded")), false),
        (with("name", json!("M4\nProof")), false),
        (with("name", json!("M4\u{0}Proof")), false),
        (with("name", json!("M4\u{85}Proof")), false),
        (with("name", json!("Pair review")), false),
        (with("name", json!("n".repeat(256))), true),
        (with("name", json!("n".repeat(257))), false),
        (json!([required_proof(1), required_proof(2)]), false),
        (with("perf_cycles", json!({})), true),
        (with("perf_cycles", json!({"max_cycles": 1})), true),
        (with("perf_cycles", json!({"max_cycles": 4})), true),
        (with("perf_cycles", json!({"max_cycles": 0})), false),
        (with("perf_cycles", json!({"max_cycles": 5})), false),
        (json!([cycling("a"), required_proof(1)]), true),
        (json!([cycling("a"), cycling("b")]), false),
    ] {
        world.extra_checks = checks;
        let config = world.config();
        assert_eq!(config.validate().is_ok(), valid, "{}", world.extra_checks);
    }
}

#[test]
fn an_extra_required_check_counts_only_from_its_app() {
    let (world, engine) = proof_world();
    world
        .facts()
        .checks
        .push(check(PROOF, PROOF_APP + 1, "success"));
    let mut without_app = check(PROOF, PROOF_APP, "success");
    without_app["app"] = json!(null);
    world.facts().checks.push(without_app);
    world.facts().statuses = vec![json!({"id": 9, "context": PROOF, "state": "success"})];
    world.pass(&engine).unwrap();
    assert!(world.alerts().is_empty());

    world.facts().checks.push(proof(2, "success"));
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
}

#[test]
fn a_pending_extra_check_goes_to_the_founder_once_after_its_timeout() {
    for run in [None, Some(pending_proof(2))] {
        let (world, engine) = proof_world();
        world.facts().checks[0]["status"] = json!("in_progress");
        world.pass(&engine).unwrap();
        world.clock.advance(5_000);
        world.facts().checks[0]["status"] = json!("completed");
        world.facts().checks.extend(run);
        world.pass(&engine).unwrap();
        world.clock.advance(599);
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert!(world.alerts().is_empty(), "time counts from the review");

        world.clock.advance(1);
        let engine = world.restart(engine);
        for _ in 0..2 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.alerts(), ["needs_decision"]);
        assert!(held(&world, &engine));
    }
}

#[test]
fn an_unreadable_pending_time_starts_again() {
    for payload in ["not json", r#"{"first_seen_at": 9999999999}"#] {
        let (world, engine) = proof_world();
        let work = Work {
            key: format!("extra_check_pending:{PR}:{HEAD}:{PROOF}"),
            issue: ISSUE,
            state: WorkState::Active,
            payload: payload.to_owned(),
        };
        world
            .rt
            .block_on(engine.state().settle_work([work], None, NOW))
            .unwrap();
        world.pass(&engine).unwrap();
        world.clock.advance(599);
        world.pass(&engine).unwrap();
        assert!(world.alerts().is_empty(), "{payload}");
        world.clock.advance(1);
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), ["needs_decision"], "{payload}");
    }
}

#[test]
fn a_rerun_of_a_completed_extra_check_gets_its_full_time() {
    let (world, engine) = proof_world();
    world.pass(&engine).unwrap();
    world.facts().checks.push(proof(2, "success"));
    world.pass(&engine).unwrap();
    world.clock.advance(5_000);
    world.facts().checks[2] = pending_proof(3);
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
    assert!(!held(&world, &engine));
}

#[test]
fn an_unsuccessful_extra_check_is_held_until_a_rerun_passes() {
    for conclusion in ["neutral", "skipped", "cancelled", "failure", "timed_out"] {
        let (world, engine) = proof_world();
        world.facts().checks.push(proof(2, conclusion));
        for _ in 0..2 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.alerts(), ["needs_decision"], "{conclusion}");
        assert!(held(&world, &engine), "{conclusion}");

        world.facts().checks.push(proof(3, "success"));
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(
            world.alerts(),
            ["needs_decision", "ready_for_founder"],
            "{conclusion}"
        );
        assert_eq!((world.wakes(), world.facts().count("resume")), (0, 0));
    }
}

#[test]
fn the_founder_decides_before_other_extra_checks_finish() {
    let other = json!({"name": "other", "app_id": 5, "pending_timeout_secs": 600});
    for (required, conclusion, alerts) in [
        (
            [required_proof(600), other.clone()],
            "skipped",
            &["needs_decision"][..],
        ),
        (
            [other.clone(), required_proof(600)],
            "failure",
            &["needs_decision"][..],
        ),
        ([other, required_proof(600)], "success", &[][..]),
    ] {
        let mut world = World::new();
        world.extra_checks = json!(required);
        let engine = handed_back(&world);
        world.facts().checks.push(proof(2, conclusion));
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts, "{conclusion}");
    }
}

#[test]
fn a_failed_extra_check_never_wakes_its_lane() {
    let (world, engine) = proof_world();
    world.facts().checks.push(proof(2, "failure"));
    report_failed_check(&world);
    for _ in 0..3 {
        world.pass(&engine).unwrap();
    }
    assert_eq!((world.wakes(), world.facts().count("resume")), (0, 0));
    assert_eq!(
        world.alerts(),
        ["needs_decision"],
        "only the handoff alerts"
    );

    world.facts().checks[1] = check("check", 5, "failure");
    world.pass(&engine).unwrap();
    assert_eq!(world.wakes(), 1, "the lane can fix the other check");
    let asked = world.judge.asked.lock().unwrap();
    let failed = asked[0].1["failed_checks"].as_array().unwrap();
    let names: Vec<_> = failed.iter().map(|check| &check["name"]).collect();
    assert_eq!(names, ["check"], "the judge sees no proof");
}

#[test]
fn a_failure_of_an_earlier_head_wakes_nothing() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().checks[1] = check("check", 5, "failure");
    world.facts().checked_head = Some(HEAD.into());
    report_failed_check(&world);
    world.facts().pulls.get_mut(&PR).unwrap()["head"]["sha"] = json!(MAIN);
    for _ in 0..2 {
        world.pass(&engine).unwrap();
    }
    assert_eq!((world.wakes(), world.facts().count("resume")), (0, 0));

    world.facts().checked_head = Some(MAIN.into());
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 1));
}

#[test]
fn a_failed_check_wakes_only_the_stopped_lane_of_its_open_pull_request() {
    type Change = fn(&mut Facts);
    let cases: [(&str, Change); 8] = [
        ("retired lane", |facts| {
            facts.lanes[0]["state"] = json!("retired");
        }),
        ("merged lane", |facts| {
            facts.lanes[0]["state"] = json!("merged");
        }),
        ("cancelled", |facts| {
            facts.checks[1] = check("check", 5, "cancelled");
        }),
        ("skipped", |facts| {
            facts.checks[1] = check("check", 5, "skipped");
        }),
        ("another pull request", |facts| {
            facts.lanes[0]["pr_number"] = json!(PR + 1);
        }),
        ("running lane", |facts| {
            facts.lanes[0]["state"] = json!("running");
        }),
        ("lane of another owner", |facts| {
            facts.lanes[0]["attempt_id"] = json!("foreign");
        }),
        ("closed", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["state"] = json!("closed");
        }),
    ];
    for (name, change) in cases {
        let world = World::new();
        let engine = handed_back(&world);
        world.facts().checks[1] = check("check", 5, "failure");
        report_failed_check(&world);
        change(&mut world.facts());
        world.pass(&engine).unwrap();
        assert_eq!(
            (world.wakes(), world.facts().count("resume")),
            (0, 0),
            "{name}"
        );
    }
}

fn failing_episode_world() -> (World, Engine) {
    let mut world = World::new();
    world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
    world.facts().episode = active_episode();
    let engine = handed_back(&world);
    world.facts().checks[1] = check("check", 5, "failure");
    report_failed_check(&world);
    (world, engine)
}

#[test]
fn a_failed_check_wakes_nothing_while_its_episode_is_inactive() {
    let (world, engine) = failing_episode_world();
    world.facts().episode["active"] = json!(false);
    for _ in 0..2 {
        world.pass(&engine).unwrap();
    }
    assert_eq!((world.wakes(), world.facts().count("resume")), (0, 0));
    assert_eq!(world.alerts(), ["needs_decision"]);

    world.facts().episode["active"] = json!(true);
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 1));
}

#[test]
fn each_failing_run_of_a_head_is_judged_once() {
    let world = World::new();
    let engine = handed_back(&world);
    world.answer(|_| Ok(json!({"action": "wait", "reason_code": "already_handled"})));
    report_failed_check(&world);
    for (id, wakes) in [(10, 1), (11, 2)] {
        let mut failure = check("check", 5, "failure");
        failure["id"] = json!(id);
        world.facts().checks[1] = failure;
        for _ in 0..2 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), wakes, "run {id}");
    }
}

#[test]
fn a_failure_that_ends_while_it_is_judged_resumes_no_lane() {
    type Change = fn(&mut Facts);
    let cases: [(&str, Change); 10] = [
        ("inactive episode", |facts| {
            facts.episode["active"] = json!(false);
        }),
        ("lane of another pull request", |facts| {
            facts.lanes[0]["pr_number"] = json!(PR + 1);
        }),
        ("retired lane", |facts| {
            facts.lanes[0]["state"] = json!("retired");
        }),
        ("another attempt", |facts| {
            facts.lanes[0]["attempt_id"] = json!("foreign");
        }),
        ("edited issue", |facts| {
            facts.issues.get_mut(&ISSUE).unwrap()["body"] = json!("edited");
        }),
        ("issue outside the goal", |facts| {
            facts.issues.get_mut(&ISSUE).unwrap()["labels"] = json!([]);
        }),
        ("armed", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["auto_merge"] = json!({});
        }),
        ("new head", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["head"]["sha"] = json!(MAIN);
        }),
        ("passing rerun", |facts| {
            facts.checks[1] = check("check", 5, "success");
        }),
        ("closed", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["state"] = json!("closed");
        }),
    ];
    for (name, change) in cases {
        let (world, engine) = failing_episode_world();
        let facts = Arc::clone(&world.facts);
        world.answer(move |_| {
            change(&mut facts.lock().unwrap());
            Ok(json!({"action": "resume", "reason_code": "fixable_in_scope"}))
        });
        world.pass(&engine).unwrap();
        assert_eq!(
            (world.wakes(), world.facts().count("resume")),
            (1, 0),
            "{name}"
        );
        let counters = world.rt.block_on(engine.state().counters(NOW)).unwrap();
        assert_eq!(counters.open_lanes, 0, "{name}");
    }
}

#[test]
fn a_status_and_a_check_run_with_one_id_are_different_failures() {
    let mut run_without_app = check("other", 5, "failure");
    run_without_app["id"] = json!(87);
    run_without_app["app"] = json!(null);
    for (run, alerts) in [
        (proof(87, "failure"), &["needs_decision"][..]),
        (run_without_app, &[][..]),
    ] {
        let (world, engine) = proof_world();
        world.facts().statuses = vec![json!({"id": 87, "context": "ci", "state": "failure"})];
        report_failed_check(&world);
        let facts = Arc::clone(&world.facts);
        world.answer(move |_| {
            let mut facts = facts.lock().unwrap();
            facts.statuses[0]["state"] = json!("success");
            facts.checks.push(run.clone());
            Ok(json!({"action": "resume", "reason_code": "fixable_in_scope"}))
        });
        world.pass(&engine).unwrap();
        assert_eq!((world.wakes(), world.facts().count("resume")), (1, 0));
        let counters = world.rt.block_on(engine.state().counters(NOW)).unwrap();
        assert_eq!(counters.open_lanes, 0);

        world.facts().reconcile.clear();
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts);
    }
}

#[test]
fn a_judged_resume_waits_until_its_facts_hold_again() {
    let (world, engine) = failing_episode_world();
    world.facts().refusals = 1;
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 1));

    world.facts().episode_checks_left = Some(1);
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().episode_checks_left, Some(0));
    world.facts().episode_checks_left = None;
    world.facts().episode["active"] = json!(true);
    world.facts().checks[1] = check("check", 5, "success");
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 1));

    world.facts().checks[1] = check("check", 5, "failure");
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 2));
}

#[test]
fn a_judged_resume_does_not_pass_to_another_attempt() {
    let (world, engine) = failing_episode_world();
    world.facts().refusals = 1;
    world.pass(&engine).unwrap();
    let revision = issue_revision(&world);
    world.rt.block_on(async {
        let state = engine.state();
        let reserved = state.reserve_lane((ISSUE, &revision), (1, 4), 9, NOW);
        let Reservation::Granted(job) = reserved.await.unwrap() else {
            panic!("no lane job is open");
        };
        let attempt = "attempt-2".to_owned();
        state.lane_started(job, attempt, NOW).await.unwrap();
        state.release_job(job, NOW).await.unwrap();
    });
    world.facts().lane(2, "exited", Some(PR));
    world.answer(|_| Ok(json!({"action": "wait", "reason_code": "already_handled"})));
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (2, 1));
}

#[test]
fn a_wake_judge_sees_bounded_fields_of_at_most_five_failed_checks() {
    let world = World::new();
    let engine = handed_back(&world);
    let long = format!("a{}", "\u{e9}".repeat(2_000));
    let mut verbose = check(&long, 5, "failure");
    verbose["id"] = json!(10);
    verbose["output"] = json!({"title": long, "summary": long, "text": "never passed on"});
    let mut malformed = check("malformed", 5, "timed_out");
    malformed["id"] = json!(11);
    malformed["output"] = json!({"title": 7, "summary": null});
    let mut bare = check("bare", 5, "failure");
    bare["id"] = json!(12);
    bare["output"] = json!("text");
    {
        let mut facts = world.facts();
        facts.checks.extend([bare, malformed, verbose]);
        facts.statuses = (20..24)
            .map(|id| json!({"id": id, "context": format!("status {id}"), "state": "failure"}))
            .collect();
    }
    report_failed_check(&world);
    world.pass(&engine).unwrap();

    let asked = world.judge.asked.lock().unwrap();
    let cut = |bytes: usize| format!("a{}", "\u{e9}".repeat((bytes - 1) / 2));
    let plain = |id: u64, name: &str, app: Option<u64>, conclusion: Option<&str>| {
        json!({"id": id, "name": name, "app_id": app, "conclusion": conclusion,
               "title": null, "summary": null})
    };
    assert_eq!(
        asked[0].1["failed_checks"],
        json!([
            {"id": 10, "name": cut(128), "app_id": 5, "conclusion": "failure",
             "title": cut(200), "summary": cut(1_000)},
            plain(11, "malformed", Some(5), Some("timed_out")),
            plain(12, "bare", Some(5), Some("failure")),
            plain(20, "status 20", None, None),
            plain(21, "status 21", None, None),
        ])
    );
}

#[test]
fn a_head_is_ready_only_when_every_gate_holds() {
    type Change = fn(&World);
    fn set(world: &World, key: &str, value: Value) {
        world.facts().pulls.get_mut(&PR).unwrap()[key] = value;
    }
    fn once_per_pr(world: &World) {
        let config = format!("{REPO_CONFIG}pair: {{ evidence_repeat: once-per-pr }}\n");
        world.facts().repo_config = config;
    }
    let cases: [(&str, Change, &[&str]); 36] = [
        ("ready", |_| {}, &["ready_for_founder"]),
        (
            "acceptance input only",
            |w| w.facts().files = vec![file("e2e/seed-display.json")],
            &["ui_qa_required"],
        ),
        (
            "UI path",
            |w| w.facts().files = vec![file("web/app/page.tsx")],
            &["ui_qa_required"],
        ),
        (
            "shared path",
            |w| w.facts().files = vec![file("web/lib/theme.ts")],
            &["ui_qa_required"],
        ),
        (
            "moved UI file",
            |w| {
                w.facts().files = vec![
                    json!({"filename": "web/old.tsx", "previous_filename": "web/app/old.tsx", "status": "renamed", "changes": 0}),
                ];
            },
            &["ui_qa_required"],
        ),
        (
            "migration",
            |w| w.facts().files = vec![file("db/migrations/7.ts")],
            &["needs_decision"],
        ),
        (
            "inline DDL",
            |w| {
                w.facts().files[0]["patch"] =
                    json!("@@ -1 +1 @@\n-a\n+await sql`CREATE INDEX a ON b (c)`");
            },
            &["needs_decision"],
        ),
        (
            "DDL over two lines",
            |w| {
                w.facts().files[0]["patch"] =
                    json!("@@ -0,0 +1,2 @@\n+CREATE UNIQUE\n+INDEX x ON t(c)");
            },
            &["needs_decision"],
        ),
        (
            "TRUNCATE without TABLE",
            |w| {
                w.facts().files[0]["patch"] = json!("@@ -1 +1 @@\n-a\n+TRUNCATE apps;");
            },
            &["needs_decision"],
        ),
        (
            "patch with fewer changes than the file",
            |w| w.facts().files[0]["changes"] = json!(9),
            &["needs_decision"],
        ),
        (
            "patch that ends inside a hunk",
            |w| w.facts().files[0]["patch"] = json!("@@ -1,5 +1,5 @@\n-a\n+b"),
            &["needs_decision"],
        ),
        (
            "move without its old path",
            |w| {
                w.facts().files =
                    vec![json!({"filename": "web/server/x.ts", "status": "renamed", "changes": 0})];
            },
            &["needs_decision"],
        ),
        (
            "moved backend file",
            |w| {
                w.facts().files = vec![
                    json!({"filename": "web/server/x.ts", "previous_filename": "web/server/y.ts", "status": "renamed", "changes": 0}),
                ];
            },
            &["ready_for_founder"],
        ),
        (
            "section without a receipt",
            |w| set(w, "body", json!("## Checks\nunchecked")),
            &["needs_decision"],
        ),
        (
            "receipt of another head",
            |w| {
                set(
                    w,
                    "body",
                    json!(format!("## Checks\nEvidence result: pass {MAIN} pnpm t")),
                );
            },
            &["needs_decision"],
        ),
        (
            "base changed during the diff",
            |w| w.facts().changes_during_diff = json!({"base": {"ref": "release"}}),
            &["needs_decision"],
        ),
        (
            "more files since the diff",
            |w| w.facts().changes_during_diff = json!({"changed_files": 2}),
            &["needs_decision"],
        ),
        (
            "same files after the diff",
            |w| w.facts().changes_during_diff = json!({"changed_files": 1}),
            &["ready_for_founder"],
        ),
        (
            "changed end of a statement",
            |w| {
                w.facts().files[0]["patch"] = json!(
                    "@@ -1,2 +1,2 @@\n CREATE INDEX idx\n-ON apps (name);\n+ON apps (price);"
                );
            },
            &["needs_decision"],
        ),
        (
            "changed body between non-ASCII dollar quotes",
            |w| {
                w.facts().files[0]["patch"] = json!(
                    "@@ -1,4 +1,4 @@\n CREATE FUNCTION f() RETURNS int AS $café$\n SELECT 1;\n-SELECT 2;\n+SELECT 3;\n $café$ LANGUAGE SQL;"
                );
            },
            &["needs_decision"],
        ),
        (
            "comments removed before an unchanged statement",
            |w| {
                w.facts().files[0]["patch"] = json!(
                    "@@ -1,3 +1 @@\n--- obsolete note\n--- second note\n CREATE INDEX idx ON apps (price);"
                );
            },
            &["ready_for_founder"],
        ),
        (
            "receipt of another head, once per pull request",
            |w| {
                once_per_pr(w);
                set(
                    w,
                    "body",
                    json!(format!("## Checks\nEvidence result: pass {MAIN} pnpm t")),
                );
            },
            &["needs_decision"],
        ),
        (
            "failure hidden by another head, once per pull request",
            |w| {
                once_per_pr(w);
                let body = format!(
                    "## Checks\nEvidence result: fail {HEAD} pnpm t\nEvidence result: pass {MAIN} pnpm t"
                );
                set(w, "body", json!(body));
            },
            &["needs_decision"],
        ),
        (
            "own receipt, once per pull request",
            once_per_pr,
            &["ready_for_founder"],
        ),
        (
            "draft since the diff",
            |w| w.facts().changes_during_diff = json!({"draft": true}),
            &[],
        ),
        (
            "receipts removed during the diff",
            |w| w.facts().changes_during_diff = json!({"body": "## Checks\n"}),
            &["needs_decision"],
        ),
        (
            "unreadable file",
            |w| {
                w.facts().files = vec![
                    json!({"filename": "web/server/x.ts", "status": "modified", "changes": 9}),
                ];
            },
            &["needs_decision"],
        ),
        (
            "incomplete diff",
            |w| set(w, "changed_files", json!(2)),
            &["needs_decision"],
        ),
        (
            "another base",
            |w| set(w, "base", json!({"ref": "release"})),
            &["needs_decision"],
        ),
        (
            "no receipts",
            |w| set(w, "body", json!("## What\nx")),
            &["needs_decision"],
        ),
        (
            "failed receipt",
            |w| {
                set(
                    w,
                    "body",
                    json!(format!("## Checks\nEvidence result: fail {HEAD} pnpm t")),
                );
            },
            &["needs_decision"],
        ),
        (
            "review by another App",
            |w| w.facts().checks[0] = check("Pair review", 5, "success"),
            &[],
        ),
        (
            "skipped review",
            |w| w.facts().checks[0]["conclusion"] = json!("skipped"),
            &[],
        ),
        (
            "failed gate",
            |w| w.facts().checks[1]["conclusion"] = json!("failure"),
            &[],
        ),
        ("conflict", |w| set(w, "mergeable", json!(false)), &[]),
        (
            "armed",
            |w| set(w, "auto_merge", json!({"merge_method": "squash"})),
            &["pre_armed_pr_halted"],
        ),
    ];
    for (name, change, alerts) in cases {
        let world = World::new();
        let engine = handed_back(&world);
        change(&world);
        if name == "armed" {
            world.facts().refined("web/server/listing.ts#readPage");
        }
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts, "{name}");
        if name == "armed" {
            assert_eq!(
                world.facts().launches(),
                1,
                "an armed pull request halts admissions"
            );
        }
    }
}

#[test]
fn a_handoff_ends_with_its_head_and_its_gates() {
    let world = World::new();
    let engine = handed_back(&world);
    world.pass(&engine).unwrap();
    world.facts().checks[1] = check("check", 5, "failure");
    world.pass(&engine).unwrap();
    world.facts().checks[1] = check("check", 5, "success");
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder", "needs_decision"]);

    {
        let mut facts = world.facts();
        let pull = facts.pulls.get_mut(&PR).unwrap();
        pull["head"]["sha"] = json!(MAIN);
        pull["body"] = json!(format!("## Checks\nEvidence result: pass {MAIN} pnpm t"));
    }
    world.pass(&engine).unwrap();
    assert_eq!(
        world.alerts(),
        ["ready_for_founder", "needs_decision", "ready_for_founder"]
    );
}

#[test]
fn an_alert_is_sent_at_most_once_whatever_happens_around_it() {
    for (status, sent) in [(200, 1), (429, 2), (500, 1)] {
        let world = World::new();
        let engine = handed_back(&world);
        world.facts().telegram_status = [status].into();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().telegram.len(), sent, "HTTP {status}");
    }

    let world = World::new();
    let engine = handed_back(&world);
    world.rt.block_on(async {
        engine.pass().await.unwrap();
        let taken = engine.state().begin_delivery(NOW).await.unwrap();
        assert!(
            taken.is_some(),
            "the crash comes while the alert is being sent"
        );
    });
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert!(world.facts().telegram.is_empty());
    let counters = world.rt.block_on(engine.state().counters(NOW)).unwrap();
    assert_eq!(
        (counters.uncertain_alerts, counters.undelivered_alerts),
        (1, 0)
    );
}

#[test]
fn a_drain_finishes_the_active_pull_request_only() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().checks[1] = check("check", 5, "failure");
    world.facts().reconcile = vec![
        json!({"action": "wake_check_failed", "pr_number": PR, "issue": ISSUE, "failed_checks": ["check"]}),
    ];
    world.rt.block_on(engine.set_draining(true)).unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(
        world.facts().count("resume"),
        1,
        "the active work may go on"
    );
    {
        let mut facts = world.facts();
        facts.reconcile.clear();
        facts.checks[1] = check("check", 5, "success");
        facts.lanes[0]["state"] = json!("exited");
    }
    let mode = world.rt.block_on(engine.set_draining(true)).unwrap();
    assert_eq!(mode, Mode::Draining);
    let engine = world.restart(engine);
    assert_eq!(engine.mode(), Mode::Draining);
    world.facts().candidates = vec![ISSUE];
    world.facts().refined("web/server/listing.ts#readPage");
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
    assert_eq!((world.wakes(), world.facts().launches()), (1, 1));

    world.rt.block_on(engine.set_draining(false)).unwrap();
    world.pass(&engine).unwrap();
    assert!(world.wakes() > 1, "refinement starts again after the drain");
}

#[test]
fn an_emergency_stop_during_a_review_ends_everything_and_blocks_the_restart() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    {
        let mut facts = world.facts();
        facts.open_pull();
        facts.pulls.get_mut(&PR).unwrap()["auto_merge"] = json!({"merge_method": "squash"});
        facts.review("active", "running");
    }
    let report = world.rt.block_on(engine.emergency_stop());
    assert_eq!(report.failures, Vec::<String>::new());
    assert!(report.judge_killed && *world.judge.stops.lock().unwrap() == 1);
    assert_eq!(report.lanes_stopped.len(), 1);
    assert!(report.queued_launches_cancelled.contains(&ISSUE));
    assert!(report.reviews_cancelled.contains("active"));
    assert!(report.capabilities_revoked.contains("cap-1"));
    assert!(report.armed_pull_requests.contains(&PR));
    assert_eq!(world.facts().pulls[&PR]["state"], "open");
    assert_eq!(world.facts().count("github-write"), 0);
    let mut alerts = world.alerts();
    alerts.sort();
    assert_eq!(alerts, ["emergency_stop", "pre_armed_pr_halted"]);

    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    let health: Value =
        serde_json::from_slice(&std::fs::read(world.config().health_file()).unwrap()).unwrap();
    assert_eq!(health["emergency_stopped"], true);

    world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);
    assert!(refused(&world));
    std::fs::remove_file(world.config().interlock()).unwrap();
    assert!(!refused(&world));
}

#[test]
fn an_emergency_stop_reports_what_it_could_not_end() {
    let world = World::new();
    world.facts().review("stuck", "running");
    world.facts().reviews_ignore_cancel = true;
    let engine = world.started();
    let report = world.rt.block_on(engine.emergency_stop());
    assert_eq!(report.failures, ["review stuck still runs"]);
    let interlock: Value =
        serde_json::from_slice(&std::fs::read(world.config().interlock()).unwrap()).unwrap();
    assert_eq!(interlock["failures"], json!(report.failures));
}

#[test]
fn a_stop_while_a_judge_answers_discards_the_answer() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.answer(|_| Err(JudgeError::Stopped));
    let engine = world.started();
    let revision = issue_revision(&world);
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().count("refine.apply"), 0);
    assert!(world.alerts().is_empty());
    let started = json!({"v": 1, "lint_repairs": 0, "retry_count": 0});
    assert_eq!(payload(&world, &engine, &revision), started);
}

#[test]
fn a_judge_that_may_still_run_keeps_every_other_judge_away() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.judge.unkillable.store(true, Ordering::SeqCst);
    world.answer(|_| Err(JudgeError::StillRunning("fixture".into())));
    let engine = world.started();
    let open = |engine: &Engine| world.rt.block_on(engine.state().open_judges()).unwrap();
    for undelivered in [1, 0, 0] {
        assert!(world.pass(&engine).is_err());
        assert_eq!(open(&engine).len(), 1);
        let health = health_file(&world);
        assert_eq!(judge_in(&health), (json!(1), Some(drafting())));
        assert_eq!(health["undelivered_alerts"], undelivered);
    }
    assert_eq!(world.wakes(), 1);
    assert_eq!(world.alerts(), ["circuit_breaker"]);
    let started = json!({"v": 1, "lint_repairs": 0, "retry_count": 0});
    assert_eq!(payload(&world, &engine, &issue_revision(&world)), started);

    world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);
    assert!(refused(&world), "a restart does not overlook the judge");
    assert_eq!(*world.judge.killed.lock().unwrap(), [JUDGE]);

    let engine = world.engine();
    let report = world.rt.block_on(engine.emergency_stop());
    assert!(!report.judge_killed);
    assert_eq!(open(&engine).len(), 1);
    world.judge.unkillable.store(false, Ordering::SeqCst);
    let report = world.rt.block_on(engine.emergency_stop());
    assert!(report.judge_killed);
    assert!(open(&engine).is_empty());
    assert_eq!(judge_in(&health_file(&world)), (json!(0), None));
}

fn health_file(world: &World) -> Value {
    serde_json::from_slice(&std::fs::read(world.config().health_file()).unwrap()).unwrap()
}

fn open_holds(world: &World, engine: &Engine) -> u32 {
    let health = world.rt.block_on(engine.health()).unwrap();
    health.counters.open_holds
}

/// The number of open judges, and the judge that the health names.
fn judge_in(health: &Value) -> (Value, Option<Value>) {
    let named = health.get("active_judge").cloned();
    (health["open_judges"].clone(), named)
}

fn drafting() -> Value {
    json!({"role": "drafter", "issue": ISSUE})
}

#[test]
fn the_health_names_a_judge_exactly_while_its_job_is_open() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    let path = world.config().health_file();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let reports = Arc::clone(&seen);
    world.answer(move |request| {
        let health = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        reports.lock().unwrap().push(judge_in(&health));
        match request.role {
            JudgeRole::Drafter => Ok(json!({"draft_markdown": DRAFT})),
            _ => Err(JudgeError::TimedOut),
        }
    });
    let engine = world.started();
    world.pass(&engine).unwrap();
    let verifying = json!({"role": "verifier", "issue": ISSUE});
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (json!(1), Some(drafting())),
            (json!(1), Some(verifying.clone()))
        ]
    );
    assert_eq!(judge_in(&health_file(&world)), (json!(0), None));
}

#[test]
fn a_health_file_that_cannot_be_written_keeps_the_answer_and_no_job() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    let path = world.config().health_file();
    world.answer(move |_| {
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        Err(JudgeError::Stopped)
    });
    let engine = world.started();
    world.pass(&engine).unwrap();
    let open = world.rt.block_on(engine.state().open_judges()).unwrap();
    assert!(open.is_empty(), "the job is released");
    assert_eq!(world.wakes(), 1);
}

#[test]
fn a_cancelled_judge_is_not_named_any_more() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.judge.hang.store(true, Ordering::SeqCst);
    let engine = world.started();
    world.rt.block_on(async {
        {
            let mut pass = Box::pin(engine.pass());
            tokio::select! {
                _ = &mut pass => panic!("the judge hangs"),
                () = world.judge.hanging.notified() => {}
            }
            let health = engine.health().await.unwrap();
            assert_eq!(health.active_judge.unwrap().issue, ISSUE);
        }
        assert_eq!(engine.health().await.unwrap().active_judge, None);
    });
}

#[test]
fn an_offline_emergency_stop_runs_every_step_that_it_can() {
    type Damage = fn(&World);
    let cases: [(&str, Damage, &[&str]); 5] = [
        ("whole host", |_| {}, &[]),
        (
            "judge survives",
            |world| world.judge.unkillable.store(true, Ordering::SeqCst),
            &["leftover judge: "],
        ),
        (
            "no Telegram token",
            |world| std::fs::remove_file(world.dir.path().join("token")).unwrap(),
            &["alert: "],
        ),
        (
            "unreadable database",
            |world| {
                std::fs::remove_file(world.config().database()).unwrap();
                std::fs::create_dir(world.config().database()).unwrap();
            },
            &["state: "],
        ),
        (
            "unwritable interlock",
            |world| std::fs::create_dir(world.config().interlock()).unwrap(),
            &["interlock: ", "interlock: "],
        ),
    ];
    for (name, damage, failures) in cases {
        let world = World::new();
        let token = world.dir.path().join("token");
        std::fs::write(&token, "1:t").unwrap();
        std::fs::set_permissions(&token, Permissions::from_mode(0o600)).unwrap();
        world.facts().refined("web/server/listing.ts#readPage");
        let engine = world.started();
        world.pass(&engine).unwrap();
        world.facts().review("active", "running");
        world.rt.block_on(async {
            let state = engine.state();
            let job = state.reserve_judge(ISSUE, None, (9, 9), NOW).await.unwrap();
            let Reservation::Granted(job) = job else {
                panic!("expected a free judge slot");
            };
            state.judge_started(job, JUDGE).await.unwrap();
            state.shutdown().await.unwrap();
        });
        drop(engine);
        damage(&world);

        let stop = stop_offline(world.config(), world.judge.clone(), world.clock.clone());
        let report = world.rt.block_on(stop).unwrap();
        assert_eq!(report.failures.len(), failures.len(), "{name}: {report:?}");
        for (failure, step) in report.failures.iter().zip(failures) {
            assert!(failure.starts_with(step), "{name}: {failure}");
        }
        assert!(world.config().interlock().exists(), "{name}");
        assert_eq!(report.lanes_stopped.len(), 1, "{name}");
        assert!(report.queued_launches_cancelled.contains(&ISSUE), "{name}");
        assert!(report.reviews_cancelled.contains("active"), "{name}");
        assert!(report.capabilities_revoked.contains("cap-1"), "{name}");
        let knows_judge = !matches!(name, "judge survives" | "unreadable database");
        assert_eq!(report.judge_killed, knows_judge, "{name}");
        if name != "unwritable interlock" {
            let interlock: Value =
                serde_json::from_slice(&std::fs::read(world.config().interlock()).unwrap())
                    .unwrap();
            assert_eq!(interlock, json!(report), "{name}");
        }
        assert_eq!(
            world.alerts().is_empty(),
            name == "no Telegram token",
            "{name}"
        );
    }
}

#[test]
fn an_emergency_stop_freezes_even_if_its_interlock_cannot_be_written() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    std::fs::create_dir(world.config().interlock()).unwrap();
    let report = world.rt.block_on(engine.emergency_stop());
    assert_eq!(report.failures.len(), 2, "{report:?}");
    assert_eq!(engine.mode(), Mode::Stopped);
    assert_eq!(report.lanes_stopped.len(), 1);
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
}

#[test]
fn an_undrain_in_flight_cannot_undo_an_emergency_stop() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.rt.block_on(engine.set_draining(true)).unwrap();
    let blocker = rusqlite::Connection::open(world.config().database()).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    world.rt.block_on(async {
        let mut undrain = Box::pin(engine.set_draining(false));
        let mut stop = Box::pin(engine.emergency_stop());
        std::future::poll_fn(|cx| {
            assert!(undrain.as_mut().poll(cx).is_pending());
            assert!(stop.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(engine.mode(), Mode::Stopped);
        blocker.execute_batch("COMMIT").unwrap();
        let (undrained, _) = tokio::join!(undrain, stop);
        assert!(undrained.is_err());
    });
    assert_eq!(engine.mode(), Mode::Stopped);
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 0);
}

#[test]
fn a_running_daemon_adopts_the_interlock_of_another_process() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    std::fs::write(world.config().interlock(), "{}").unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(engine.mode(), Mode::Stopped);
    assert_eq!(world.facts().launches(), 0);
}

#[test]
fn any_armed_pull_request_halts_admissions() {
    type Lanes = fn(&mut Facts);
    let cases: [(&str, Lanes, usize); 3] = [
        ("no lane", |_| {}, 0),
        (
            "a later attempt without a pull request",
            |facts| {
                facts.lane(1, "exited", Some(PR));
                facts.lane(2, "exited", None);
            },
            0,
        ),
        ("a live lane", |facts| facts.lane(1, "running", Some(PR)), 1),
    ];
    for (name, lanes, stops) in cases {
        let world = World::new();
        {
            let mut facts = world.facts();
            facts.refined("web/server/listing.ts#readPage");
            facts.open_pull();
            facts.pulls.get_mut(&PR).unwrap()["auto_merge"] = json!({"merge_method": "squash"});
            lanes(&mut facts);
        }
        let engine = world.started();
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 0, "{name}");
        assert_eq!(world.facts().count("stop"), stops, "{name}");
        assert_eq!(world.alerts(), ["pre_armed_pr_halted"], "{name}");
    }
}

#[test]
fn scoped_pr_only_protection_ignores_proven_unrelated_armed_prs_and_fails_closed() {
    type Setup = fn(&mut Facts);
    let foreign_pr = 88_u64;
    fn unrelated_armed_pr(facts: &mut Facts) {
        facts.issues.insert(
            9001,
            issue(9001, "Normal bug", &["area: web", "priority: p2"], ""),
        );
        facts.pulls.insert(
            88,
            json!({
                "number": 88, "state": "open", "draft": false,
                "auto_merge": {"merge_method": "squash"},
                "mergeable": true, "changed_files": 1,
                "updated_at": "2027-01-15T08:05:00Z",
                "head": {"sha": HEAD, "ref": "fix/9001-unrelated"}, "base": {"ref": "main"},
                "body": "Closes #9001",
            }),
        );
        facts.closing_links.insert(
            88,
            json!({
                "state": "OPEN", "headRefOid": HEAD, "headRefName": "fix/9001-unrelated",
                "updatedAt": "2027-01-15T08:05:00Z",
                "closingIssuesReferences": {
                    "pageInfo": {"hasNextPage": false},
                    "nodes": [{"number": 9001, "repository": {"nameWithOwner": REPO}}],
                }
            }),
        );
    }

    let cases: [(&str, Setup, bool); 14] = [
        ("proven unrelated armed PR", |_| {}, false),
        (
            "no local lane but perf-regression closing issue",
            |facts| {
                facts.pulls.get_mut(&88).unwrap()["head"]["ref"] = json!("fix/3576-perf");
                facts.closing_links.get_mut(&88).unwrap()["headRefName"] = json!("fix/3576-perf");
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["nodes"] =
                    json!([{"number": ISSUE, "repository": {"nameWithOwner": REPO}}]);
            },
            true,
        ),
        (
            "unbound live local lane matching unrelated issue",
            |facts| {
                facts.lanes.push(json!({
                    "attempt_id": "attempt-unbound", "repo": REPO, "issue": 9001,
                    "attempt_num": 1, "state": "running", "route": "claude", "account": "primary",
                    "pr_number": null, "started_at": "2027-01-15T08:00:00Z",
                }));
            },
            true,
        ),
        (
            "multiple closing issues where one is perf-regression",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["nodes"] = json!([
                    {"number": 9001, "repository": {"nameWithOwner": REPO}},
                    {"number": ISSUE, "repository": {"nameWithOwner": REPO}},
                ]);
            },
            true,
        ),
        (
            "truncated closing links fail closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["pageInfo"]
                    ["hasNextPage"] = json!(true);
            },
            true,
        ),
        (
            "failed GraphQL closing-link read fails closed",
            |facts| {
                facts.graphql_down = true;
            },
            true,
        ),
        (
            "empty closing links with branch hint fail closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["nodes"] =
                    json!([]);
            },
            true,
        ),
        (
            "cross-repo-only closing links with branch hint fail closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["nodes"] =
                    json!([{"number": 9001, "repository": {"nameWithOwner": "other/repo"}}]);
            },
            true,
        ),
        (
            "conflicting observed and live branch names fail closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["headRefName"] =
                    json!("fix/9001-different");
            },
            true,
        ),
        (
            "stale same-SHA GraphQL updatedAt fails closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["updatedAt"] =
                    json!("2027-01-15T08:04:00Z");
            },
            true,
        ),
        (
            "null node in closing links fails closed",
            |facts| {
                facts.closing_links.get_mut(&88).unwrap()["closingIssuesReferences"]["nodes"] = json!([
                    {"number": 9001, "repository": {"nameWithOwner": REPO}},
                    null
                ]);
            },
            true,
        ),
        (
            "missing labels field on live issue fails closed",
            |facts| {
                facts.issues.insert(
                    9001,
                    json!({
                        "number": 9001,
                        "title": "Normal bug",
                        "state": "open",
                        "body": "",
                    }),
                );
            },
            true,
        ),
        (
            "missing freshness timestamps fail closed",
            |facts| {
                facts
                    .pulls
                    .get_mut(&88)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove("updated_at");
                facts
                    .closing_links
                    .get_mut(&88)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove("updatedAt");
            },
            true,
        ),
        (
            "missing branch identity fails closed",
            |facts| {
                facts.pulls.get_mut(&88).unwrap()["head"]["ref"] = json!("");
                facts.closing_links.get_mut(&88).unwrap()["headRefName"] = json!("");
            },
            true,
        ),
    ];

    for (name, setup, should_halt) in cases {
        let mut world = World::new();
        world.protect_labels = vec!["perf-regression".into()];
        {
            let mut facts = world.facts();
            facts.refined("web/server/listing.ts#readPage");
            unrelated_armed_pr(&mut facts);
            setup(&mut facts);
        }
        let engine = world.started();
        world.pass(&engine).unwrap();
        if should_halt {
            assert_eq!(world.facts().launches(), 0, "{name}");
            assert_eq!(world.alerts(), ["pre_armed_pr_halted"], "{name}");
        } else {
            assert_eq!(world.facts().launches(), 1, "{name}");
            assert_eq!(world.alerts(), Vec::<String>::new(), "{name}");
            let report = world.rt.block_on(engine.emergency_stop());
            assert!(
                report.armed_pull_requests.contains(&foreign_pr),
                "{name}: emergency_stop still inventories all armed PRs"
            );
        }
    }
}

#[test]
fn a_later_attempt_does_not_hide_a_ready_pull_request() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().lane(2, "exited", None);
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
}

#[test]
fn a_ready_alert_that_waits_ends_with_its_head() {
    type Change = fn(&mut Facts);
    let cases: [(&str, Change); 5] = [
        ("same head of a resumed lane", |facts| {
            facts.lanes[0]["state"] = json!("running");
            facts.checks[0]["conclusion"] = json!("failure");
        }),
        ("new head", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["head"]["sha"] = json!(MAIN);
            facts.checks[0]["status"] = json!("in_progress");
        }),
        ("new head of a resumed lane", |facts| {
            facts.pulls.get_mut(&PR).unwrap()["head"]["sha"] = json!(MAIN);
            facts.lanes[0]["state"] = json!("running");
        }),
        ("closed", |facts| {
            facts.pulls.clear();
        }),
        ("issue outside the goal", |facts| {
            facts.issues.get_mut(&ISSUE).unwrap()["labels"] = json!([]);
            facts.checks[0]["conclusion"] = json!("failure");
        }),
    ];
    for (name, change) in cases {
        let world = World::new();
        let engine = handed_back(&world);
        world.facts().telegram_status = [429].into();
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), ["ready_for_founder"], "{name}: refused");
        change(&mut world.facts());
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts().len(), 1, "{name}");
    }

    let world = World::new();
    let engine = handed_back(&world);
    world.facts().telegram_status = [429].into();
    world.pass(&engine).unwrap();
    world.facts().checks[0]["status"] = json!("in_progress");
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts().len(), 1);
    world.facts().checks[0]["status"] = json!("completed");
    world.pass(&engine).unwrap();
    assert_eq!(
        world.alerts(),
        ["ready_for_founder", "ready_for_founder"],
        "the head is ready again and its alert never arrived"
    );
}

#[test]
fn a_resume_drops_the_waiting_ready_alert_in_the_same_pass() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().telegram_status = [429].into();
    world.pass(&engine).unwrap();
    world.facts().reconcile =
        vec![json!({"action": "wake_review_changes_requested", "pr_number": PR, "issue": ISSUE})];
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().count("resume"), 1);
    assert_eq!(world.alerts(), ["ready_for_founder"]);
}

#[test]
fn a_base_that_moves_during_the_diff_is_checked_again() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().changes_during_diff = json!({"base": {"ref": "main", "sha": MAIN}});
    world.pass(&engine).unwrap();
    assert!(world.alerts().is_empty());
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
}

#[test]
fn an_overdue_lane_without_a_launch_answer_ends_before_reconciliation() {
    for (launch, stops) in [(Launch::StartsSilently, 1), (Launch::Vanishes, 0)] {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        world.facts().launch = launch;
        let engine = world.started();
        world.pass(&engine).unwrap();
        world.facts().pr_only = json!({});
        world.clock.advance(3601);
        assert!(world.pass(&engine).is_err());
        assert_eq!(world.facts().count("stop"), stops);
        let job = world.rt.block_on(engine.state().open_lane()).unwrap();
        assert!(job.is_some(), "only a reconciliation releases the job");
    }
}

#[test]
fn a_refresh_needs_an_active_episode() {
    for active in [true, false] {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        {
            let mut facts = world.facts();
            facts.episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": active, "expires_at": NOW + 60});
            facts.candidates = vec![ISSUE];
            facts.disposition = "refresh";
        }
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().count("refine.refresh"), usize::from(active));
        assert_eq!(world.alerts().is_empty(), active);
    }
}

pub fn active_episode() -> Value {
    json!({"issue": ISSUE, "case_id": "store_listing_page", "active": true, "expires_at": NOW + 60})
}

pub fn issue_revision(world: &World) -> String {
    let body = world.facts().issues[&ISSUE]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    foreman_contract::sha256::sha256_hex(body.as_bytes())
}

fn work_state(world: &World, engine: &Engine, revision: &str) -> Option<WorkState> {
    let key = format!("refine:{ISSUE}:{revision}");
    world
        .rt
        .block_on(engine.state().work(&key))
        .unwrap()
        .map(|work| work.state)
}

pub fn live_applies(world: &World) -> usize {
    world
        .facts()
        .calls
        .iter()
        .filter(|(op, params)| op == "refine.apply" && params["dry_run"] == false)
        .count()
}

fn set_admission_active(world: &World) {
    let mut facts = world.facts();
    facts.episode_status = 200;
    facts.episode = active_episode();
}

#[test]
fn an_inactive_episode_defers_refinement_without_spending_wakes_or_failing() {
    type Deactivate = fn(&mut Facts);
    let cases: [(&str, Deactivate); 3] = [
        ("inactive episode", |facts| {
            facts.episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": false, "expires_at": NOW + 60});
        }),
        ("expired episode", |facts| {
            facts.episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": true, "expires_at": NOW});
        }),
        ("admission endpoint error", |facts| {
            facts.episode = active_episode();
            facts.episode_status = 500;
        }),
    ];
    for (name, deactivate) in cases {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        {
            let mut facts = world.facts();
            facts.candidates = vec![ISSUE];
            deactivate(&mut facts);
        }
        let revision = issue_revision(&world);
        let engine = world.started();
        for _ in 0..2 {
            world.pass(&engine).unwrap();
        }
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 0, "{name}");
        assert_eq!(world.facts().count("refine.brief"), 0, "{name}");
        assert_eq!(world.facts().count("refine.apply"), 0, "{name}");
        assert_eq!(world.facts().launches(), 0, "{name}");
        assert_eq!(work_state(&world, &engine, &revision), None, "{name}");
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");

        set_admission_active(&world);
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "{name}");
        assert_eq!(world.facts().count("refine.brief"), 1, "{name}");
        assert_eq!(live_applies(&world), 1, "{name}");
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(WorkState::Done),
            "{name}"
        );
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "{name}");
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");
    }
}

#[test]
fn an_inactive_episode_before_apply_keeps_a_verified_draft_across_restarts() {
    type Deactivate = fn(&mut Facts);
    let cases: [(&str, Deactivate); 3] = [
        ("inactive episode", |facts| {
            facts.episode["active"] = json!(false);
        }),
        ("expired episode", |facts| {
            facts.episode["expires_at"] = json!(NOW);
        }),
        ("admission endpoint error", |facts| {
            facts.episode_status = 500;
        }),
    ];
    for (name, deactivate) in cases {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        {
            let mut facts = world.facts();
            facts.candidates = vec![ISSUE];
            facts.episode = active_episode();
        }
        let revision = issue_revision(&world);
        let facts = Arc::clone(&world.facts);
        world.answer(move |request| {
            if request.role == JudgeRole::Drafter {
                return Ok(json!({"draft_markdown": DRAFT}));
            }
            deactivate(&mut facts.lock().unwrap());
            Ok(pass_verdict())
        });
        let engine = world.started();
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "{name}");
        assert_eq!(world.facts().count("refine.brief"), 1, "{name}");
        assert_eq!(live_applies(&world), 0, "{name}");
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(WorkState::Verified),
            "{name}"
        );
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");

        set_admission_active(&world);
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "{name}");
        assert_eq!(world.facts().count("refine.brief"), 1, "{name}");
        assert_eq!(live_applies(&world), 1, "{name}");
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(WorkState::Done),
            "{name}"
        );
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "{name}");
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");
    }
}

#[test]
fn a_mutated_or_unadmitted_issue_before_apply_still_fails_terminally() {
    type BreakIssue = fn(&mut Facts);
    for (name, break_issue) in [
        (
            "closed during verification",
            (|facts| {
                facts.issues.get_mut(&ISSUE).unwrap()["state"] = json!("closed");
                facts.episode["active"] = json!(false);
            }) as BreakIssue,
        ),
        ("unadmitted during verification", |facts| {
            facts.issues.get_mut(&ISSUE).unwrap()["labels"] = json!([]);
            facts.episode["active"] = json!(false);
        }),
    ] {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        {
            let mut facts = world.facts();
            facts.candidates = vec![ISSUE];
            facts.episode = active_episode();
        }
        let revision = issue_revision(&world);
        let facts = Arc::clone(&world.facts);
        world.answer(move |request| {
            if request.role == JudgeRole::Drafter {
                return Ok(json!({"draft_markdown": DRAFT}));
            }
            break_issue(&mut facts.lock().unwrap());
            Ok(pass_verdict())
        });
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(live_applies(&world), 0, "{name}");
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(WorkState::Failed),
            "{name}"
        );
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");
    }

    for (name, draft_body, stored_revision) in [
        ("stale revision on stored draft", DRAFT.to_owned(), "stale"),
        (
            "corrupt draft bytes on stored draft",
            format!("{DRAFT} "),
            "",
        ),
    ] {
        let mut world = World::new();
        world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
        {
            let mut facts = world.facts();
            facts.candidates = vec![ISSUE];
            facts.episode = json!({"issue": ISSUE, "case_id": "store_listing_page", "active": false, "expires_at": NOW + 60});
        }
        let revision = issue_revision(&world);
        let payload = json!({
            "markdown": draft_body,
            "sha256": foreman_contract::sha256::sha256_hex(DRAFT.as_bytes()),
            "revision": if stored_revision.is_empty() { revision.as_str() } else { stored_revision },
        });
        let engine = world.started();
        let work = Work {
            key: format!("refine:{ISSUE}:{revision}"),
            issue: ISSUE,
            state: WorkState::Verified,
            payload: payload.to_string(),
        };
        world
            .rt
            .block_on(engine.state().settle_work([work], None, NOW))
            .unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 0, "{name}");
        assert_eq!(live_applies(&world), 0, "{name}");
        assert_eq!(
            work_state(&world, &engine, &revision),
            Some(WorkState::Failed),
            "{name}"
        );
        assert_eq!(world.alerts(), ["needs_decision"], "{name}");
    }
}

#[test]
fn an_overdue_lane_ends_whatever_else_fails_and_beside_a_judge() {
    type Failure = fn(&mut Facts);
    let failures: [(&str, Failure); 2] = [
        ("GitHub is down", |facts| facts.github_down = true),
        ("PR-only mode is lost", |facts| facts.pr_only = json!({})),
    ];
    for (name, fail) in failures {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        let engine = world.started();
        world.pass(&engine).unwrap();
        fail(&mut world.facts());
        assert!(world.pass(&engine).is_err(), "{name}");
        assert_eq!(world.facts().count("stop"), 0, "{name}");
        world.clock.advance(3601);
        assert!(world.pass(&engine).is_err(), "{name}");
        assert_eq!(world.facts().count("stop"), 1, "{name}");
        assert!(
            world.alerts().contains(&"budget_exhausted".to_owned()),
            "{name}"
        );
    }

    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    world.facts().candidates = vec![ISSUE];
    world.judge.hang.store(true, Ordering::SeqCst);
    world.rt.block_on(async {
        let mut pass = Box::pin(engine.pass());
        tokio::select! {
            _ = &mut pass => panic!("the judge hangs"),
            () = world.judge.hanging.notified() => {}
        }
        world.clock.advance(3601);
        engine.enforce_lane_deadline().await.unwrap();
    });
    assert_eq!(world.facts().count("stop"), 1);
}

#[test]
fn a_refused_start_spends_no_attempt_and_is_tried_again() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    world.facts().refusals = 3;
    let engine = world.started();
    for attempt in 1..=4 {
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), attempt);
    }
    assert_eq!(world.facts().lanes.len(), 1);
    assert!(world.alerts().is_empty());

    for (code, resumes, alerts) in [
        ("pressure_high", 2, &[][..]),
        ("forbidden", 1, &["needs_decision"][..]),
    ] {
        let world = World::new();
        let engine = handed_back(&world);
        {
            let mut facts = world.facts();
            facts.checks[1] = check("check", 5, "failure");
            facts.reconcile = vec![
                json!({"action": "wake_check_failed", "pr_number": PR, "issue": ISSUE, "failed_checks": ["check"]}),
            ];
            facts.refusals = 1;
            facts.refusal_code = code;
        }
        for _ in 0..3 {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.wakes(), 1, "{code}");
        assert_eq!(world.facts().count("resume"), resumes, "{code}");
        assert_eq!(world.alerts(), alerts, "{code}");
    }
}

#[test]
fn a_launch_that_failed_inside_foremand_spends_its_attempt() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    world.facts().refusals = 9;
    world.facts().refusal_code = "internal_error";
    let engine = world.started();
    for _ in 0..4 {
        world.pass(&engine).unwrap();
        world.clock.advance(601);
        world.pass(&engine).unwrap();
    }
    assert_eq!(world.facts().launches(), 2);
    assert_eq!(world.alerts(), ["budget_exhausted"]);
}

#[test]
fn every_sent_alert_is_scrubbed() {
    let world = World::new();
    world.facts().issues.insert(
        ISSUE,
        issue(
            ISSUE,
            "Performance regression: see https://evil.example select * from users",
            &["perf-regression"],
            "x",
        ),
    );
    world.facts().batch = vec![ISSUE];
    let engine = world.started();
    world.pass(&engine).unwrap();
    let facts = world.facts();
    assert_eq!(
        facts.telegram,
        ["foreman needs_decision\nreason outside_goal\nissue 3576"]
    );
    assert!(facts.telegram.iter().all(|text| is_scrubbed(text)));
}

fn exit_latest_lane(world: &World, exit_cause: Option<&str>) {
    let mut facts = world.facts();
    let lane = facts.lanes.last_mut().unwrap();
    lane["state"] = json!("exited");
    lane["pr_number"] = Value::Null;
    if let Some(cause) = exit_cause {
        lane["exit_cause"] = json!(cause);
    }
}

fn edit_issue_body(world: &World, suffix: &str) {
    let mut facts = world.facts();
    let body = facts.issues[&ISSUE]["body"].as_str().unwrap().to_owned();
    facts.issues.get_mut(&ISSUE).unwrap()["body"] = json!(format!("{body}\n{suffix}"));
}

#[test]
fn an_intentional_hand_back_holds_the_unchanged_revision_until_edited() {
    for cause in [
        "exited(0): hand_back (spec_gap)",
        "unknown: hand_back (spec_gap)",
        "exited(0): hand_back (founder_step), left to the founder",
        "exited(0): ask_user (spec_gap)",
        "exited(0): not_actionable",
        "hand_back (spec_gap)",
    ] {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "{cause}");

        exit_latest_lane(&world, Some(cause));
        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "{cause}: held across restart");
        assert_eq!(world.alerts(), ["needs_decision"], "{cause}");

        edit_issue_body(&world, "Clarification from founder.");
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 2, "{cause}: unblocked on edit");
        assert_eq!(world.alerts(), ["needs_decision"], "{cause}");
    }

    let mut world = World::new();
    world.budgets["max_lane_attempts_per_issue"] = json!(3);
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    world.facts().lane(2, "exited", None);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    assert_eq!(world.alerts(), ["needs_decision"]);

    edit_issue_body(&world, "Edited after external attempt.");
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 2);
    exit_latest_lane(&world, Some("exited(1)"));
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 3);
}

#[test]
fn non_hand_back_exits_and_external_lanes_do_not_hold_relaunch() {
    for cause in [
        None,
        Some("exited(1)"),
        Some("stopped"),
        Some("signaled(9)"),
        Some("exited(1): hand_back (spec_gap)"),
        Some("signaled(15): hand_back (spec_gap)"),
        Some("stopped: hand_back"),
        Some("exited(1): failed (spec_gap)"),
        Some("not_logged_in: exited(1)"),
        Some("not_logged_in: hand_back (spec_gap)"),
    ] {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        let engine = world.started();
        world.pass(&engine).unwrap();
        exit_latest_lane(&world, cause);
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 2, "{cause:?}");
        assert_eq!(world.alerts(), ["needs_decision"], "{cause:?}");
    }

    let world = World::new();
    {
        let mut facts = world.facts();
        facts.refined("web/server/listing.ts#readPage");
        facts.lane(1, "exited", None);
        facts.lanes[0]["exit_cause"] = json!("exited(0): hand_back (spec_gap)");
    }
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    assert!(world.alerts().is_empty());
}

#[test]
fn a_hand_back_holds_only_its_launched_revision_including_silent_starts() {
    for launch in [Launch::Answers, Launch::StartsSilently] {
        let world = World::new();
        world.facts().refined("web/server/listing.ts#readPage");
        world.facts().launch = launch;
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1);

        edit_issue_body(&world, "Edited while attempt 1 ran.");
        exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
        let engine = world.restart(engine);
        world.facts().launch = Launch::Answers;
        world.pass(&engine).unwrap();
        if launch == Launch::StartsSilently {
            world.pass(&engine).unwrap();
        }
        assert_eq!(world.facts().launches(), 2);
        assert_eq!(world.alerts(), ["needs_decision"]);
    }

    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    world.facts().launch = Launch::StartsSilently;
    let engine = world.started();
    world.pass(&engine).unwrap();
    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    let engine = world.restart(engine);
    world.facts().launch = Launch::Answers;
    for _ in 0..3 {
        world.pass(&engine).unwrap();
    }
    assert_eq!(world.facts().launches(), 1);
    assert_eq!(world.alerts(), ["needs_decision"]);

    edit_issue_body(&world, "Edited after silent-start hand-back.");
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 2);
}

#[test]
fn a_pre_upgrade_hand_back_holds_observed_revision_without_overwriting_on_edit() {
    for with_external in [false, true] {
        let world = World::new();
        {
            let mut facts = world.facts();
            facts.refined("web/server/listing.ts#readPage");
            facts.lane(1, "exited", None);
            facts.lanes[0]["exit_cause"] = json!("exited(0): hand_back (spec_gap)");
            if with_external {
                facts.lane(2, "exited", None);
            }
        }
        let engine = world.started();
        let conn = rusqlite::Connection::open(world.config().database()).unwrap();
        conn.execute(
            "INSERT INTO job_reservations
                 (kind, issue, state, baseline_attempt, attempt_id, review_allowance, created_at, updated_at)
             VALUES ('lane', ?1, 'released', 0, 'attempt-1', 4, ?2, ?2)",
            (ISSUE as i64, NOW),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO budgets (scope, kind, used) VALUES (?1, 'lane', 1)",
            (format!("issue:{ISSUE}"),),
        )
        .unwrap();
        drop(conn);

        world.pass(&engine).unwrap();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 0, "external={with_external}");
        assert_eq!(
            world.alerts(),
            ["needs_decision"],
            "external={with_external}"
        );

        edit_issue_body(&world, "Edited after pre-upgrade hand-back.");
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "external={with_external}");
        assert_eq!(
            world.alerts(),
            ["needs_decision"],
            "external={with_external}"
        );
    }
}

pub fn inspected(world: &World, engine: &Engine) -> Value {
    world.rt.block_on(engine.inspect(Some(ISSUE))).unwrap()
}

/// The word after `reason` in each alert sent so far.
pub fn alert_reasons(world: &World) -> Vec<String> {
    let facts = world.facts();
    let reason = |text: &String| {
        let mut lines = text.lines();
        lines.find_map(|line| Some(line.strip_prefix("reason ")?.to_owned()))
    };
    facts.telegram.iter().filter_map(reason).collect()
}

#[test]
fn a_refinement_that_was_given_up_stores_why_and_names_it_in_its_alert() {
    type Arrange = fn(&mut World);
    let finding = |evidence: &str| json!({"quote": "q", "evidence": evidence, "correction": "c"});
    let asks = |questions: &str| format!("{DRAFT}\n## Open questions\n\n{questions}\n");
    let plain = || DRAFT.to_owned();
    let none = || json!([]);
    let refuse: Arrange = |world| {
        let refusal = json!({"reasons": ["#3576 is outside the goal"]});
        world.facts().preview_refusals = [refusal].into();
    };
    let lint: Arrange = |world| {
        world.budgets["max_lint_repairs"] = json!(1);
        world.facts().preview_refusals = vec![gaps(&["evidence-plan"]); 2].into();
    };
    let one_round: Arrange = |world| world.budgets["max_refine_rounds"] = json!(1);
    let few_wakes: Arrange = |world| {
        world.budgets["max_wakes_per_issue"] = json!(3);
        world.facts().preview_refusals = [gaps(&["evidence-plan"])].into();
    };
    let edited: Arrange = |world| {
        let facts = Arc::clone(&world.facts);
        world.answer(move |request| {
            if request.role == JudgeRole::Drafter {
                return Ok(json!({"draft_markdown": DRAFT}));
            }
            facts.lock().unwrap().issues.get_mut(&ISSUE).unwrap()["body"] = json!("edited");
            Ok(pass_verdict())
        });
    };
    let same: Arrange = |_| {};
    let revise = verdict(json!({"verdict": "revise", "findings": [finding("wrong caller")]}));
    let blocked = verdict(json!({
        "verdict": "revise", "findings": [finding("no limit is set")], "founder_questions": true,
        "questions": ["Who calls it?", "Founder call: which limit?"],
    }));
    for (reason, arrange, draft, answer, questions, reasons, spent) in [
        (
            "founder_questions",
            same,
            asks("- Investigation: who calls it?\n- Founder call: which limit?\n- Which page?"),
            pass_verdict(),
            json!(["- Founder call: which limit?", "- Which page?"]),
            none(),
            (1, 0),
        ),
        (
            "founder_questions",
            same,
            plain(),
            blocked,
            json!(["Founder call: which limit?", "Who calls it?"]),
            json!(["no limit is set"]),
            (1, 0),
        ),
        (
            "gated_touches",
            same,
            plain(),
            verdict(json!({"touches": ["web/server/a.ts", "db/migrations/2.sql"]})),
            none(),
            json!(["db/migrations/2.sql"]),
            (1, 0),
        ),
        (
            "preview_refused",
            refuse,
            plain(),
            pass_verdict(),
            none(),
            json!(["#3576 is outside the goal"]),
            (1, 0),
        ),
        (
            "lint_repairs_exhausted",
            lint,
            plain(),
            pass_verdict(),
            none(),
            json!(["evidence-plan fixture"]),
            (1, 1),
        ),
        (
            "investigation_questions",
            one_round,
            asks("- Investigation: who calls it?"),
            pass_verdict(),
            none(),
            json!(["who calls it?"]),
            (1, 0),
        ),
        (
            "revisions_exhausted",
            one_round,
            plain(),
            revise,
            none(),
            json!(["wrong caller"]),
            (1, 0),
        ),
        (
            "wakes_exhausted",
            few_wakes,
            plain(),
            pass_verdict(),
            none(),
            json!(["evidence-plan fixture"]),
            (1, 0),
        ),
        (
            "apply_refused",
            edited,
            plain(),
            pass_verdict(),
            none(),
            json!(["the draft or the issue changed"]),
            (1, 0),
        ),
    ] {
        let mut world = World::new();
        world.facts().candidates = vec![ISSUE];
        scripted(&world, vec![draft], vec![answer]);
        arrange(&mut world);
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(alert_reasons(&world), [reason]);
        let engine = world.restart(engine);
        let report = inspected(&world, &engine);
        let ended = &report["terminal_work"][0];
        assert_eq!(ended["details_available"], true, "{reason}");
        let expected = json!({
            "v": 1, "hold_reason": reason, "draft_round": spent.0, "lint_repairs_used": spent.1,
            "base_sha": MAIN, "updated_at": NOW, "founder_questions": questions,
            "refusal_reasons": reasons, "truncated": false,
        });
        assert_eq!(ended["details"], expected, "{reason}");
    }
}

#[test]
fn work_that_ran_out_of_retries_or_cannot_be_read_stores_its_cause() {
    let exhausted =
        json!({"v": 1, "lint_repairs": 1, "retry_count": 3, "last_error_code": "timed_out"});
    for (budget, active, reason, causes) in [
        (
            9,
            exhausted.to_string(),
            "judge_retries_exhausted",
            json!(["last_error_code: timed_out", "retry_count: 3"]),
        ),
        (
            3,
            String::new(),
            "wakes_exhausted",
            json!(["last_error_code: timed_out", "retry_count: 0"]),
        ),
        (
            9,
            "{".to_owned(),
            "corrupt_work",
            json!(["the stored active work cannot be read"]),
        ),
    ] {
        let mut world = World::new();
        world.budgets["max_wakes_per_issue"] = json!(budget);
        world.facts().candidates = vec![ISSUE];
        failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1);
        let engine = world.started();
        store_work(&world, &engine, WorkState::Active, active);
        world.pass(&engine).unwrap();
        let report = inspected(&world, &engine);
        let details = &report["terminal_work"][0]["details"];
        assert_eq!(details["hold_reason"], reason);
        assert_eq!(details["refusal_reasons"], causes, "{reason}");
        assert_eq!(alert_reasons(&world), [reason]);
    }
}

#[test]
fn an_ended_wake_stores_its_decision() {
    type Arrange = fn(&mut World);
    let same: Arrange = |_| {};
    let refused: Arrange = |world| {
        let mut facts = world.facts();
        facts.refusals = 1;
        facts.refusal_code = "forbidden";
    };
    let reviewed: Arrange = |world| {
        for round in 0..4 {
            world.facts().review(&format!("r{round}"), "completed");
        }
    };
    let judge = |action: &str, reason: &str| json!({"action": action, "reason_code": reason});
    let resume = || judge("resume", "fixable_in_scope");
    for (decision, attempts, arrange, answer, state, alerts) in [
        ("resumed", 2, same, resume(), "done", &[][..]),
        (
            "wait",
            2,
            same,
            judge("wait", "already_handled"),
            "done",
            &[],
        ),
        (
            "escalated",
            2,
            same,
            judge("escalate", "unclear"),
            "done",
            &["judge_escalate"],
        ),
        (
            "judge_fault",
            2,
            same,
            judge("merge", "unclear"),
            "failed",
            &["judge_fault"],
        ),
        (
            "review_rounds_exhausted",
            2,
            reviewed,
            resume(),
            "failed",
            &["review_rounds_exhausted"],
        ),
        (
            "resume_refused",
            2,
            refused,
            resume(),
            "failed",
            &["resume_refused"],
        ),
        (
            "lane_exhausted",
            1,
            same,
            resume(),
            "done",
            &["lane_attempts_exhausted"],
        ),
    ] {
        let mut world = World::new();
        world.budgets["max_lane_attempts_per_issue"] = json!(attempts);
        let engine = handed_back(&world);
        world.facts().checks[1] = check("check", 5, "failure");
        report_failed_check(&world);
        arrange(&mut world);
        world.answer(move |_| Ok(answer.clone()));
        let attempt = world.facts().lanes[0]["attempt_id"].clone();
        world.pass(&engine).unwrap();
        let report = inspected(&world, &engine);
        let ended = &report["terminal_work"][0];
        assert_eq!(ended["state"], state, "{decision}");
        let expected =
            json!({"v": 1, "decision": decision, "attempt_id": attempt, "updated_at": NOW});
        assert_eq!(ended["details"], expected, "{decision}");
        assert_eq!(alert_reasons(&world), alerts, "{decision}");
    }

    let (world, engine) = proof_world();
    world.facts().checks.push(proof(2, "failure"));
    report_failed_check(&world);
    world.pass(&engine).unwrap();
    let report = inspected(&world, &engine);
    let decision = &report["terminal_work"][0]["details"]["decision"];
    assert_eq!(decision, "extra_required_check_failed");
    assert_eq!(alert_reasons(&world), ["extra_check_failed"]);
}

#[test]
fn a_judged_resume_keeps_its_bare_attempt_across_a_restart_until_the_lane_starts() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().checks[1] = check("check", 5, "failure");
    report_failed_check(&world);
    world.facts().refusals = 1;
    let attempt = world.facts().lanes[0]["attempt_id"].clone();
    world.pass(&engine).unwrap();
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let stored = || {
        conn.query_row(
            "SELECT state, payload_json FROM pending_work WHERE work_key GLOB 'wake:*'",
            (),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .unwrap()
    };
    let judged = ("verified".to_owned(), attempt.as_str().unwrap().to_owned());
    assert_eq!(stored(), judged);

    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (1, 2));
    let (state, payload) = stored();
    let ended: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(
        (state.as_str(), &ended["decision"]),
        ("done", &json!("resumed"))
    );
    assert_eq!(ended["attempt_id"], attempt);
}

#[test]
fn the_records_of_an_earlier_release_are_reported_without_details() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    world.pass(&engine).unwrap();
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    for (key, state, payload) in [
        ("refine:3576:a", "failed", ""),
        ("refine:3576:b", "failed", r#"{"v":2}"#),
        ("wake:3576:40:a", "done", "attempt-1"),
        ("wake:3576:40:b", "failed", ""),
        ("refine:3576:c", "active", "{"),
        ("extra_check_pending:40:a:b", "active", "not json"),
    ] {
        conn.execute(
            "INSERT INTO pending_work VALUES (?1, ?2, ?3, ?4, ?5)",
            (key, ISSUE as i64, state, payload, NOW),
        )
        .unwrap();
    }
    let legacy = json!({"status": "needs_decision", "case_id": null, "issue": ISSUE, "pr": null, "head_sha": null});
    conn.execute(
        "INSERT INTO delivery_ledger VALUES ('old', 'o', 'telegram', ?1, 'pending', ?2, ?2)",
        (legacy.to_string(), NOW + 1),
    )
    .unwrap();
    let revisions = || {
        let mut rows = conn
            .prepare("SELECT work_key, payload_json FROM pending_work WHERE work_key GLOB 'lane_revision:*'")
            .unwrap();
        let rows = rows.query_map((), |row| Ok((row.get(0)?, row.get(1)?)));
        rows.unwrap()
            .map(Result::unwrap)
            .collect::<Vec<(String, String)>>()
    };
    let recorded = revisions();
    assert_eq!(recorded[0].1, issue_revision(&world));

    let engine = world.restart(engine);
    let report = inspected(&world, &engine);
    let ended = report["terminal_work"].as_array().unwrap();
    assert_eq!(ended.len(), 4);
    for row in ended {
        assert_eq!(row["details_available"], false, "{row}");
        assert!(row["details"].is_null(), "{row}");
    }
    assert_eq!(report["active_work"][0]["retry_count"], 0);
    assert!(report["pending_extra_checks"][0]["first_seen_at"].is_null());
    assert_eq!(report["recent_alerts"][0]["source_id"], "old");
    assert!(report["recent_alerts"][0]["reason"].is_null());
    assert_eq!(report["recent_alerts"][1]["reason"], "lane_no_pull_request");
    let attempt = &world.facts().lanes[0]["attempt_id"].clone();
    assert_eq!(&report["no_pr_exits"][0]["attempt_id"], attempt);

    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1, "the revision is still held");
    assert_eq!(revisions(), recorded);
    assert_eq!(world.alerts(), ["needs_decision", "needs_decision"]);
}

#[test]
fn an_inspection_reports_budgets_waits_and_the_pause_of_one_issue_or_all() {
    let mut world = World::new();
    world.budgets["max_daily_wakes"] = json!(9);
    world.facts().candidates = vec![ISSUE];
    failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1);
    let engine = world.started();
    let inspect = |issue| world.rt.block_on(engine.inspect(issue)).unwrap();
    let unknown = inspect(Some(7));
    assert_eq!(
        unknown["budgets"]["issues"],
        json!([{"issue": 7, "wakes_used": 0, "lane_attempts_used": 0}])
    );
    assert_eq!(unknown["admission_pause"]["reason"], "none");
    world.pass(&engine).unwrap();
    for issue in [None, Some(ISSUE)] {
        let report = inspect(issue);
        assert_eq!(report["mode"], "running");
        assert_eq!(
            report["budgets"]["daily_wakes"],
            json!({"used": 1, "limit": 9})
        );
        assert_eq!(
            report["budgets"]["issues"],
            json!([{"issue": ISSUE, "wakes_used": 1, "lane_attempts_used": 0}])
        );
        assert_eq!(
            report["active_work"],
            json!([{
                "issue": ISSUE, "revision": issue_revision(&world), "phase": "drafter",
                "retry_count": 1, "retry_after": NOW + 300, "last_error_code": "timed_out",
                "has_pending_draft": false, "updated_at": NOW,
            }])
        );
        assert_eq!(report["recent_job_reservations"][0]["kind"], "judge");
    }
    assert_eq!(inspect(Some(7))["active_work"], json!([]));
    assert_eq!(inspect(Some(7))["recent_job_reservations"], json!([]));

    world.facts().open_pull();
    world.facts().pulls.get_mut(&PR).unwrap()["auto_merge"] = json!({"merge_method": "squash"});
    world.pass(&engine).unwrap();
    assert_eq!(alert_reasons(&world), ["armed_pr"]);
    let armed = json!({"reason": "pre_armed_pr_halted", "armed_pull_requests": [PR], "armed_pull_requests_total": 1});
    assert_eq!(inspect(None)["admission_pause"], armed);
    let pause = || inspect(None)["admission_pause"]["reason"].clone();
    world.facts().paused = true;
    world.pass(&engine).unwrap();
    assert_eq!(pause(), "pre_armed_pr_halted");
    world.facts().pulls.clear();
    world.pass(&engine).unwrap();
    assert_eq!(pause(), "planner_paused");
    let confirmed = world.facts().pr_only.clone();
    world.facts().pr_only["relay_policy_error"] = json!("gone");
    assert!(world.pass(&engine).is_err());
    assert_eq!(pause(), "pr_only_policy");
    world.facts().pr_only = confirmed;
    world.pass(&engine).unwrap();
    assert_eq!(pause(), "planner_paused");
    world.facts().paused = false;
    world.pass(&engine).unwrap();
    assert_eq!(pause(), "none");
    world.rt.block_on(engine.set_draining(true)).unwrap();
    assert_eq!(inspect(None)["admission_pause"]["reason"], "draining");
    world.rt.block_on(engine.emergency_stop());
    assert_eq!(
        inspect(None)["admission_pause"]["reason"],
        "emergency_stopped"
    );
}

#[test]
fn a_held_head_reports_its_latest_reason_and_alerts_once() {
    let (world, engine) = proof_world();
    let handoff = |engine: &Engine| {
        let handoff = &inspected(&world, engine)["recent_handoffs"][0];
        (handoff["state"].clone(), handoff["hold_reason"].clone())
    };
    let held = |reason: Value| (json!("held"), reason);
    world.pass(&engine).unwrap();
    world.clock.advance(600);
    world.pass(&engine).unwrap();
    assert_eq!(handoff(&engine), held(json!("extra_check_pending_timeout")));
    world.facts().checks.push(proof(2, "failure"));
    world.pass(&engine).unwrap();
    assert_eq!(handoff(&engine), held(json!("extra_check_failed")));

    let engine = world.restart(engine);
    assert_eq!(handoff(&engine), held(Value::Null));
    world.pass(&engine).unwrap();
    assert_eq!(handoff(&engine), held(json!("extra_check_failed")));
    assert_eq!(alert_reasons(&world), ["extra_check_pending_timeout"]);

    world.facts().checks.pop();
    world.facts().checks.push(proof(3, "success"));
    world.pass(&engine).unwrap();
    assert_eq!(handoff(&engine), (json!("ready_for_founder"), Value::Null));
    world.facts().checks.pop();
    world.facts().checks.push(proof(4, "failure"));
    world.pass(&engine).unwrap();
    assert_eq!(handoff(&engine), held(json!("extra_check_failed")));
    let revision = issue_revision(&world);
    let reserved = engine
        .state()
        .reserve_lane((ISSUE, &revision), (1, 4), 9, NOW);
    world.rt.block_on(reserved).unwrap();
    assert_eq!(handoff(&engine), (json!("invalidated"), Value::Null));
}

#[test]
fn an_inspection_names_a_judge_until_its_stored_job_ends() {
    let world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.judge.hang.store(true, Ordering::SeqCst);
    let engine = world.started();
    world.rt.block_on(async {
        let mut pass = Box::pin(engine.pass());
        tokio::select! {
            _ = &mut pass => panic!("the judge hangs"),
            () = world.judge.hanging.notified() => {}
        }
        for (today, spent) in [("the same day", 1), ("the next day", 0)] {
            let report = engine.inspect(None).await.unwrap();
            assert_eq!(report["active_judge"], drafting(), "{today}");
            let budgets = &report["budgets"];
            assert_eq!(budgets["daily_wakes"]["used"], spent, "{today}");
            assert_eq!(budgets["issues"][0]["wakes_used"], 1, "{today}");
            let job = &report["recent_job_reservations"][0];
            assert_eq!(job["state"], "running", "{today}");
            world.clock.advance(86_400);
        }
        let (job, _) = engine.state().open_judges().await.unwrap()[0];
        engine.state().release_job(job, NOW).await.unwrap();
        let report = engine.inspect(None).await.unwrap();
        assert!(report["active_judge"].is_null(), "the stored job has ended");
    });
}

#[test]
fn a_handoff_that_is_not_stored_keeps_the_reason_of_its_stored_state() {
    type Change = fn(&mut Facts);
    let failure: Change = |facts| facts.checks.push(proof(2, "failure"));
    let success: Change = |facts| facts.checks.push(proof(2, "success"));
    let closed: Change = |facts| facts.pulls.clear();
    for (aborted, change, after) in [
        ("held", failure, ("held", json!("extra_check_failed"))),
        (
            "ready_for_founder",
            success,
            ("ready_for_founder", Value::Null),
        ),
        ("invalidated", closed, ("invalidated", Value::Null)),
    ] {
        let (world, engine) = proof_world();
        let handoff = || {
            let handoff = &inspected(&world, &engine)["recent_handoffs"][0];
            (handoff["state"].clone(), handoff["hold_reason"].clone())
        };
        world.pass(&engine).unwrap();
        world.clock.advance(600);
        world.pass(&engine).unwrap();
        let before = (json!("held"), json!("extra_check_pending_timeout"));
        assert_eq!(handoff(), before, "{aborted}");

        let conn = rusqlite::Connection::open(world.config().database()).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER refuse BEFORE UPDATE ON handoffs WHEN NEW.state = '{aborted}'
             BEGIN SELECT RAISE(ABORT, 'fixture'); END"
        ))
        .unwrap();
        change(&mut world.facts());
        assert!(world.pass(&engine).is_err(), "{aborted}");
        assert_eq!(handoff(), before, "{aborted}: nothing was stored");

        conn.execute_batch("DROP TRIGGER refuse").unwrap();
        world.pass(&engine).unwrap();
        assert_eq!(handoff(), (json!(after.0), after.1), "{aborted}");
    }
}

#[test]
fn an_inspection_reads_one_snapshot_around_a_concurrent_wake() {
    let world = World::new();
    let engine = world.engine();
    let database = world.config().database();
    let commit = move || {
        let day = NOW / 86_400;
        let conn = rusqlite::Connection::open(database).unwrap();
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             INSERT INTO budgets VALUES ('day:{day}', 'wake', 1), ('issue:{ISSUE}', 'wake', 1);
             INSERT INTO job_reservations
                 (kind, issue, state, baseline_attempt, review_allowance, created_at, updated_at)
             VALUES ('judge', {ISSUE}, 'reserved', 0, 0, {NOW}, {NOW});
             COMMIT;"
        ))
        .unwrap();
    };
    let spent = |report: &Value| {
        [
            report["budgets"]["daily_wakes"]["used"].as_u64().unwrap(),
            report["budgets"]["issues"][0]["wakes_used"]
                .as_u64()
                .unwrap(),
            report["recent_job_reservations"].as_array().unwrap().len() as u64,
        ]
    };
    let one_reader = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    one_reader.block_on(async {
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let gate = tokio::task::spawn_blocking(move || gate.recv().unwrap());
        let mut inspection = Box::pin(engine.inspect(Some(ISSUE)));
        std::future::poll_fn(|cx| {
            assert!(inspection.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let committed = tokio::task::spawn_blocking(commit);
        open.send(()).unwrap();
        let report = inspection.await.unwrap();
        gate.await.unwrap();
        committed.await.unwrap();
        assert_eq!(
            spent(&report),
            [0; 3],
            "the first read came before the wake"
        );
        let later = engine.inspect(Some(ISSUE)).await.unwrap();
        assert_eq!(spent(&later), [1; 3], "the wake was committed");
    });
}

#[test]
fn an_inspection_lists_at_most_a_hundred_armed_pull_requests() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    world.facts().open_pull();
    let mut pull = world.facts().pulls.remove(&PR).unwrap();
    pull["auto_merge"] = json!({"merge_method": "squash"});
    for number in 1..=101 {
        pull["number"] = json!(number);
        world.facts().pulls.insert(number, pull.clone());
    }
    let engine = world.started();
    world.rt.block_on(engine.pass()).unwrap();
    let pause = &inspected(&world, &engine)["admission_pause"];
    let listed = pause["armed_pull_requests"].as_array().unwrap();
    assert_eq!((listed.len(), &listed[0]), (100, &json!(101)));
    assert_eq!(pause["armed_pull_requests_total"], 101);
    assert_eq!(pause["reason"], "pre_armed_pr_halted");
    assert_eq!(world.facts().launches(), 0);
}

fn two_candidate_world() -> (World, u64) {
    let second = ISSUE + 1;
    let mut world = World::new();
    world.goal["allowed_issues"] = json!([ISSUE, second]);
    world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
    let body = world.facts().issues[&ISSUE]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut facts = world.facts();
    facts.issues.insert(
        second,
        issue(
            second,
            "Performance regression: store_listing_page",
            &[
                "perf-regression",
                "area: web",
                "priority: p1",
                "spec: draft",
            ],
            &body,
        ),
    );
    facts.candidates = vec![ISSUE, second];
    facts.episode = json!({
        "issue": second, "case_id": "store_listing_page",
        "active": true, "expires_at": NOW + 60,
    });
    drop(facts);
    (world, second)
}

#[test]
fn pending_alerts_flush_before_refinement_judges_and_update_health() {
    let (world, second) = two_candidate_world();
    let facts = Arc::clone(&world.facts);
    let path = world.config().health_file();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&observed);
    world.answer(move |request| {
        if request.role == JudgeRole::Drafter {
            let health: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let sent = facts.lock().unwrap().telegram.clone();
            seen.lock()
                .unwrap()
                .push((sent, health["undelivered_alerts"].clone()));
            return Ok(json!({"draft_markdown": DRAFT}));
        }
        Ok(pass_verdict())
    });
    let engine = world.started();
    world.rt.block_on(engine.pass()).unwrap();
    assert_eq!(
        *observed.lock().unwrap(),
        [(
            vec![format!(
                "foreman needs_decision\nreason episode_inactive\ncase store_listing_page\nissue {ISSUE}"
            )],
            json!(0),
        )]
    );
    world.rt.block_on(engine.deliver_alerts()).unwrap();
    assert_eq!(world.alerts(), ["needs_decision"]);
    assert_eq!(live_applies(&world), 1);
    assert_eq!(world.facts().batch, vec![second]);
}

#[test]
fn a_hand_back_alert_flushes_before_another_issue_runs_a_refinement_judge() {
    let second = ISSUE + 1;
    let mut world = World::new();
    world.goal["allowed_issues"] = json!([ISSUE, second]);
    let raw_body = world.facts().issues[&ISSUE]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let mut facts = world.facts();
        facts.refined("web/server/listing.ts#readPage");
        facts.issues.insert(
            second,
            issue(
                second,
                "Performance regression: store_listing_page",
                &[
                    "perf-regression",
                    "area: web",
                    "priority: p1",
                    "spec: draft",
                ],
                &raw_body,
            ),
        );
    }
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);

    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    world.facts().candidates = vec![second];
    let facts = Arc::clone(&world.facts);
    let path = world.config().health_file();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&observed);
    world.answer(move |request| {
        if request.role == JudgeRole::Drafter {
            let health: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let locked = facts.lock().unwrap();
            seen.lock().unwrap().push((
                locked.launches(),
                locked.telegram.clone(),
                health["undelivered_alerts"].clone(),
            ));
            return Ok(json!({"draft_markdown": DRAFT}));
        }
        Ok(pass_verdict())
    });
    world.rt.block_on(engine.pass()).unwrap();
    assert_eq!(
        *observed.lock().unwrap(),
        [(
            1,
            vec![format!(
                "foreman needs_decision\nreason lane_no_pull_request\ncase store_listing_page\nissue {ISSUE}"
            )],
            json!(0),
        )]
    );
    world.rt.block_on(engine.deliver_alerts()).unwrap();
    assert_eq!(world.alerts(), ["needs_decision"]);
    assert_eq!(world.facts().launches(), 1);
    assert_eq!(live_applies(&world), 1);
}

#[test]
fn transient_telegram_failures_during_mid_pass_flush_do_not_abort_refinement() {
    for (status, sent, uncertain) in [(429, 2, 0), (500, 1, 1)] {
        let (world, second) = two_candidate_world();
        world.facts().telegram_status = [status].into();
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(world.wakes(), 2, "HTTP {status}");
        assert_eq!(live_applies(&world), 1, "HTTP {status}");
        assert_eq!(world.facts().batch, vec![second], "HTTP {status}");
        assert_eq!(world.facts().telegram.len(), sent, "HTTP {status}");
        let counters = world.rt.block_on(engine.state().counters(NOW)).unwrap();
        assert_eq!(
            (counters.undelivered_alerts, counters.uncertain_alerts),
            (0, uncertain),
            "HTTP {status}"
        );
    }
}

/// Every alert that is stored, oldest first, with its delivery state.
fn ledger(world: &World) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let mut rows = conn
        .prepare("SELECT source_id, state FROM delivery_ledger ORDER BY created_at, rowid")
        .unwrap();
    let rows = rows.query_map((), |row| Ok((row.get(0)?, row.get(1)?)));
    rows.unwrap().map(Result::unwrap).collect()
}

fn store_alert(world: &World, source: &str, state: &str) {
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let alert = json!({"status": "circuit_breaker"}).to_string();
    conn.execute(
        "INSERT INTO delivery_ledger VALUES (?1, 'o', 'telegram', ?2, ?3, ?4, ?4)",
        (source, alert, state, NOW - 1),
    )
    .unwrap();
}

fn telegram_only(world: &World, statuses: Value) -> Value {
    let mut notifier = world.telegram();
    notifier["kind"] = json!("telegram");
    notifier["alert_filter"] = statuses;
    notifier
}

#[test]
fn a_host_without_a_notifier_counts_its_holds_and_stops_offline() {
    let mut world = World::new();
    world.goal["case_title_prefix"] = json!("E2E failure: ");
    world.goal["case_ids"] = json!(["linux:linux-upgrade-doctor"]);
    world.notifier = json!({"kind": "none"});
    let refined = |touches: &str| {
        let mut facts = world.facts();
        facts.refined(touches);
        facts.issues.get_mut(&ISSUE).unwrap()["title"] =
            json!("E2E failure: linux:linux-upgrade-doctor");
    };
    refined("db/migrations/2.sql");
    let engine = world.started();
    world.pass(&engine).unwrap();
    let engine = world.restart(engine);
    assert_eq!(open_holds(&world, &engine), 1);
    refined("web/server/listing.ts#readPage");
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    assert_eq!(open_holds(&world, &engine), 0, "a lane works on it again");
    world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);

    let stop = stop_offline(world.config(), world.judge.clone(), world.clock.clone());
    let report = world.rt.block_on(stop).unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert!(world.facts().telegram.is_empty());
    assert_eq!(health_file(&world)["open_holds"], 1);
}

#[test]
fn an_alert_that_is_not_sent_is_settled_when_raised_and_leaves_earlier_ones_alone() {
    let launch = format!("launch:{ISSUE}");
    for (filter, wanted) in [
        (None, None),
        (Some(json!([])), None),
        (Some(json!(["emergency_stop"])), None),
        (Some(json!(["needs_decision"])), Some("needs_decision")),
    ] {
        let mut world = World::new();
        let engine = world.started();
        store_alert(&world, "refused", "pending");
        store_alert(&world, "interrupted", "uncertain");
        world.facts().telegram_status = [429].into();
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().telegram.len(), 1);
        world.facts().telegram.clear();

        world.notifier = filter.clone().map_or_else(
            || json!({"kind": "none"}),
            |statuses| telegram_only(&world, statuses),
        );
        world.facts().refined("db/migrations/2.sql");
        let engine = world.restart(engine);
        world.rt.block_on(engine.pass()).unwrap();
        let rows = |raised: &str, refused: &str| {
            [
                ("refused", refused),
                ("interrupted", "uncertain"),
                (&launch, raised),
            ]
            .map(|(source, state)| (source.to_owned(), state.to_owned()))
        };
        let raised = wanted.map_or("delivered", |_| "pending");
        assert_eq!(ledger(&world), rows(raised, "pending"), "{filter:?}");
        world.pass(&engine).unwrap();
        assert_eq!(ledger(&world), rows("delivered", "pending"), "{filter:?}");
        assert_eq!(world.alerts(), Vec::from_iter(wanted), "{filter:?}");
        world.facts().telegram.clear();

        world.notifier = Value::Null;
        let engine = world.restart(engine);
        world.pass(&engine).unwrap();
        assert_eq!(ledger(&world), rows("delivered", "delivered"), "{filter:?}");
        assert_eq!(world.alerts(), ["circuit_breaker"], "{filter:?}");
    }
}

#[test]
fn an_alert_filter_hides_no_hold() {
    let mut world = World::new();
    world.extra_checks = json!([required_proof(600)]);
    world.notifier = telegram_only(&world, json!(["ready_for_founder"]));
    let engine = handed_back(&world);
    world.facts().checks.push(proof(2, "failure"));
    world.pass(&engine).unwrap();
    assert!(held(&world, &engine));
    assert!(world.alerts().is_empty());
    assert_eq!(open_holds(&world, &engine), 1);

    world.facts().checks.push(proof(3, "success"));
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
    assert_eq!(open_holds(&world, &engine), 0);
}

#[test]
fn a_hold_ends_when_its_announced_head_is_ready_again_and_stays_ended_after_the_merge() {
    for (recovers_after, telegram) in [(0, 200), (60, 200), (0, 429), (60, 429)] {
        let case = format!("after {recovers_after} s, HTTP {telegram}");
        let world = World::new();
        let engine = handed_back(&world);
        world.facts().telegram_status = [telegram].into();
        world.pass(&engine).unwrap();
        world.clock.advance(60);
        world.facts().checks[1] = check("check", 5, "failure");
        report_failed_check(&world);
        world.answer(|_| Ok(json!({"action": "escalate", "reason_code": "scope_change"})));
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        assert_eq!(open_holds(&world, &engine), 1, "{case}");

        world.clock.advance(recovers_after);
        world.facts().telegram_status = [telegram].into();
        world.facts().checks[1] = check("check", 5, "success");
        world.facts().reconcile.clear();
        world.pass(&engine).unwrap();
        let engine = world.restart(engine);
        let state = || world.rt.block_on(engine.state().handoff(PR, HEAD)).unwrap();
        assert_eq!(state(), Some(HandoffState::ReadyForFounder), "{case}");
        assert_eq!(open_holds(&world, &engine), 0, "{case}");

        world.facts().pulls.get_mut(&PR).unwrap()["state"] = json!("closed");
        world.pass(&engine).unwrap();
        assert_eq!(state(), Some(HandoffState::Invalidated), "{case}");
        assert_eq!(open_holds(&world, &engine), 0, "{case}");
    }
}

#[test]
fn a_launch_ends_a_hold_once_its_lane_is_known_to_have_started() {
    type Setup = fn(&mut Facts);
    let cases: [(&str, Setup, u32); 3] = [
        ("answered", |_| {}, 0),
        ("refused and refunded", |facts| facts.refusals = 1, 1),
        (
            "started without an answer",
            |facts| facts.launch = Launch::StartsSilently,
            1,
        ),
    ];
    for (name, setup, held_after_launch) in cases {
        let world = World::new();
        world.facts().refined("db/migrations/2.sql");
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!(open_holds(&world, &engine), 1, "{name}");

        world.facts().refined("web/server/listing.ts#readPage");
        setup(&mut world.facts());
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().launches(), 1, "{name}");
        assert_eq!(open_holds(&world, &engine), held_after_launch, "{name}");
        world.pass(&engine).unwrap();
        assert_eq!(open_holds(&world, &engine), 0, "{name}");
    }
}

#[test]
fn a_granted_judge_ends_a_hold_and_a_refused_one_does_not() {
    let world = World::new();
    world.facts().refined("db/migrations/2.sql");
    let engine = world.started();
    world.pass(&engine).unwrap();
    for (daily, holds) in [(0, 1), (1, 0)] {
        let reserved = engine.state().reserve_judge(ISSUE, None, (daily, 1), NOW);
        let reserved = world.rt.block_on(reserved).unwrap();
        assert_eq!(matches!(reserved, Reservation::Granted(_)), daily == 1);
        assert_eq!(open_holds(&world, &engine), holds);
    }
}

#[test]
fn a_hold_opens_again_when_the_same_admission_check_fails_again() {
    let mut world = World::new();
    world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
    world.facts().candidates = vec![ISSUE];
    set_admission_active(&world);
    world.facts().episode_status = 500;
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), open_holds(&world, &engine)), (0, 1));

    set_admission_active(&world);
    let (facts, path) = (Arc::clone(&world.facts), world.config().health_file());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let holds = Arc::clone(&seen);
    world.answer(move |request| {
        let health: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        holds.lock().unwrap().push(health["open_holds"].clone());
        if request.role == JudgeRole::Drafter {
            return Ok(json!({"draft_markdown": DRAFT}));
        }
        facts.lock().unwrap().episode_status = 500;
        Ok(pass_verdict())
    });
    world.pass(&engine).unwrap();
    assert_eq!(*seen.lock().unwrap(), [0, 0], "a judge runs");
    assert_eq!(open_holds(&world, &engine), 1);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!((live_applies(&world), open_holds(&world, &engine)), (0, 1));
    assert_eq!(world.alerts(), ["needs_decision"]);
    let episode = (format!("episode:{ISSUE}"), "delivered".to_owned());
    assert_eq!(ledger(&world), [episode]);
}

#[test]
fn a_shared_daily_cap_holds_each_issue_with_one_alert() {
    let (mut world, _) = two_candidate_world();
    world.goal["admission_check_url"] = Value::Null;
    world.budgets["max_daily_wakes"] = json!(1);
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!(open_holds(&world, &engine), 2);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(open_holds(&world, &engine), 2);
    assert_eq!(world.alerts(), ["budget_exhausted"]);
    let cap = ("budget:daily-wakes".to_owned(), "delivered".to_owned());
    assert_eq!(ledger(&world), [cap]);
}

#[test]
fn a_draft_that_waits_again_for_the_daily_cap_is_held_again() {
    let mut world = World::new();
    world.facts().candidates = vec![ISSUE];
    world.budgets["max_daily_wakes"] = json!(1);
    scripted(&world, vec![DRAFT.to_owned()], vec![revise()]);
    let engine = world.started();
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), open_holds(&world, &engine)), (1, 1));

    world.budgets["max_daily_wakes"] = json!(2);
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(roles(&world), [JudgeRole::Drafter, JudgeRole::Verifier]);
    assert_eq!(open_holds(&world, &engine), 1);
    assert_eq!(world.alerts(), ["budget_exhausted"]);
}

#[test]
fn an_old_lane_exit_does_not_hold_an_issue_that_is_refined_again() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    world.pass(&engine).unwrap();
    assert_eq!(open_holds(&world, &engine), 1);

    edit_issue_body(&world, "\nFounder answer.\n");
    world.facts().batch.clear();
    world.facts().candidates = vec![ISSUE];
    failing(&world, JudgeRole::Drafter, FAULTS[0].1, 1);
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), open_holds(&world, &engine)), (1, 0));
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(open_holds(&world, &engine), 0);
    assert_eq!((world.wakes(), world.facts().launches()), (1, 1));
}

#[test]
fn a_lane_does_not_end_the_hold_that_it_raised_in_the_second_of_its_launch() {
    let world = World::new();
    world.facts().refined("web/server/listing.ts#readPage");
    let engine = world.started();
    world.pass(&engine).unwrap();
    exit_latest_lane(&world, Some("exited(0): hand_back (spec_gap)"));
    world.pass(&engine).unwrap();
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 1);
    assert_eq!(open_holds(&world, &engine), 1);

    edit_issue_body(&world, "\nFounder answer.\n");
    world.pass(&engine).unwrap();
    assert_eq!(world.facts().launches(), 2);
    assert_eq!(open_holds(&world, &engine), 0, "the next lane follows it");
}

#[test]
fn an_escalated_wake_is_a_hold_until_its_pull_request_is_ready() {
    let world = World::new();
    let engine = handed_back(&world);
    world.facts().checks[1] = check("check", 5, "failure");
    report_failed_check(&world);
    world.answer(|_| Ok(json!({"action": "escalate", "reason_code": "scope_change"})));
    world.clock.advance(1);
    world.pass(&engine).unwrap();
    let engine = world.restart(engine);
    assert_eq!(open_holds(&world, &engine), 1);

    world.facts().checks[1] = check("check", 5, "success");
    world.facts().reconcile.clear();
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["needs_decision", "ready_for_founder"]);
    assert_eq!(open_holds(&world, &engine), 0);
}
