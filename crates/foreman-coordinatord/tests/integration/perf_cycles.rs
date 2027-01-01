//! Cycles of a lane that answers the performance proofs of its pull request.

use std::sync::Arc;

use foreman_coordinatord::engine::Engine;
use foreman_coordinatord::judge::{JudgeError, JudgeRequest, JudgeRole};
use foreman_coordinatord::state::HandoffState;
use serde_json::{Value, json};

use crate::daemon::{
    PROOF, PROOF_APP, active_episode, alert_reasons, handed_back, held, inspected, live_applies,
    report_failed_check, roles,
};
use crate::support::{
    DRAFT, Facts, HEAD, ISSUE, Launch, MAIN, NOW, PR, REPO, World, check, verdict,
};

const NEXT_HEAD: &str = "2222222222222222222222222222222222222222";
const LAST_HEAD: &str = "3333333333333333333333333333333333333333";
const NEXT_BASE: &str = "4444444444444444444444444444444444444444";
const NO_GAIN: (&str, &str) = ("failure", "no_improvement");
const REGRESSION: (&str, &str) = ("failure", "regression");
const VERIFIED: (&str, &str) = ("success", "verified_improvement");
const STALE: (&str, &str) = ("neutral", "stale_base");

type FactsChange = fn(&mut Facts);

fn run_id(id: u64) -> String {
    format!(
        "{}{}",
        "A".repeat(24),
        ["22", "33", "44", "55", "66", "77"][id as usize % 6]
    )
}

fn receipt(id: u64, (conclusion, reason): (&str, &str)) -> Value {
    let arm = |non_db: f64| {
        json!({"p50Ms": 989.2, "p95Ms": 1200.5, "nonDbP50Ms": non_db, "zodP50Ms": 3.5,
            "responseBytes": 28_295,
            "statements": [{"callsite": "packages/core/src/listing.ts:12", "verb": "SELECT",
                "callsP50": 8.0, "wallP50Ms": 600.25, "rowsP50": 50.0}]})
    };
    json!({
        "schemaVersion": 2, "repo": REPO, "pr": PR, "issue": ISSUE,
        "caseId": "store_listing_page", "baseSha": MAIN, "headSha": HEAD,
        "toolVersion": "perfverify-2", "runId": run_id(id), "conclusion": conclusion,
        "reasonCode": reason, "pairs": 10, "base": arm(230.5), "head": arm(226.75),
        "pairedDeltaP50Ms": -7.2, "improvedPairs": 6,
    })
}

fn summary(receipt: &Value) -> String {
    let version = &receipt["schemaVersion"];
    format!("table\n\n<!-- prospector-m4-perf-proof:v{version}\n{receipt}\n-->\n")
}

fn proof_with(id: u64, conclusion: &str, summary: String) -> Value {
    let mut proof = check(PROOF, PROOF_APP, conclusion);
    proof["id"] = json!(id);
    proof["output"] = json!({"title": "never read", "summary": summary});
    proof
}

fn proof(id: u64, verdict: (&str, &str)) -> Value {
    proof_with(id, verdict.0, summary(&receipt(id, verdict)))
}

/// A proof whose receipt has other `fields`.
fn altered(id: u64, verdict: (&str, &str), fields: Value) -> Value {
    let mut receipt = receipt(id, verdict);
    for (key, value) in fields.as_object().unwrap() {
        receipt[key] = value.clone();
    }
    proof_with(id, verdict.0, summary(&receipt))
}

fn cycling_world(max_cycles: u32) -> (World, Engine) {
    let mut world = World::new();
    world.extra_checks = json!([{"name": PROOF, "app_id": PROOF_APP, "pending_timeout_secs": 600,
        "perf_cycles": {"max_cycles": max_cycles}}]);
    world.budgets["max_lane_attempts_per_issue"] = json!(5);
    world.budgets["max_wakes_per_issue"] = json!(20);
    world.goal["admission_check_url"] = json!(format!("{}/episode", world.web_uri()));
    world.facts().episode = active_episode();
    world.answer(|request| {
        Ok(match request.role {
            JudgeRole::Drafter => json!({"draft_markdown": revised()}),
            JudgeRole::Verifier => crate::support::pass_verdict(),
            JudgeRole::Wake => json!({"action": "resume", "reason_code": "fixable_in_scope"}),
            JudgeRole::ObservationJudge => unreachable!("no check is scheduled"),
        })
    });
    let engine = handed_back(&world);
    world.facts().pulls.get_mut(&PR).unwrap()["base"]["sha"] = json!(MAIN);
    (world, engine)
}

fn revised() -> String {
    format!("{DRAFT}- Scope: retained, because the reads still dominate.\n")
}

fn passes(world: &World, engine: &Engine, count: usize) {
    for _ in 0..count {
        world.pass(engine).unwrap();
    }
}

fn resumes(world: &World) -> usize {
    world.facts().count("resume")
}

fn exit_lane(world: &World, ended_at: &str) {
    let mut facts = world.facts();
    let lane = facts.lanes.last_mut().unwrap();
    lane["state"] = json!("exited");
    lane["ended_at"] = json!(ended_at);
}

fn move_head(facts: &mut Facts, head: &str) {
    let pull = facts.pulls.get_mut(&PR).unwrap();
    pull["head"]["sha"] = json!(head);
    pull["body"] = json!(format!(
        "## Checks\n\nEvidence result: pass {head} pnpm test:changed\n"
    ));
}

/// The resumed lane pushes `head`, which passes its review, and exits.
fn push(world: &World, head: &str) {
    move_head(&mut world.facts(), head);
    world.facts().checks.truncate(2);
    exit_lane(world, head);
}

fn cycle(world: &World, engine: &Engine) -> Value {
    let report = inspected(world, engine);
    assert_eq!(report["extra_check_cycles"].as_array().unwrap().len(), 1);
    report["extra_check_cycles"][0].clone()
}

#[test]
fn a_small_improvement_is_refined_on_the_open_pull_request_and_resumed_until_it_passes() {
    for verdict in [NO_GAIN, ("neutral", "partial_improvement")] {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(proof(2, verdict));
        world.pass(&engine).unwrap();
        assert_eq!(roles(&world), [JudgeRole::Drafter, JudgeRole::Verifier]);
        {
            let asked = world.judge.asked.lock().unwrap();
            for (_, context) in asked.iter() {
                let cycle = &context["perf_cycle"];
                assert_eq!(cycle["proof"]["reason_code"], verdict.1);
                let telemetry = &cycle["measurements"][0]["telemetry"];
                assert_eq!(telemetry["head"]["nonDbP50Ms"], 226.75);
                assert_eq!(telemetry["head"]["statements"][0]["verb"], "SELECT");
                assert_eq!(cycle["files"][0]["filename"], "web/server/listing.ts");
            }
            let facts = world.facts();
            let open_pr = json!({"pr_number": PR, "head_sha": HEAD});
            for op in ["refine.brief", "refine.apply"] {
                let mut calls = facts.calls.iter().filter(|(name, _)| name == op);
                assert!(
                    calls.all(|(_, params)| params["open_pr"] == open_pr),
                    "{op}"
                );
            }
        }
        assert_eq!((live_applies(&world), resumes(&world)), (1, 0));

        world.pass(&engine).unwrap();
        assert_eq!((world.wakes(), resumes(&world)), (2, 1));
        {
            let facts = world.facts();
            let (_, params) = facts.calls.iter().rfind(|(op, _)| op == "resume").unwrap();
            assert_eq!(params["reason"], "check_failed");
            let note = params["resume_note"].as_str().unwrap();
            assert!(note.len() <= 512 && !note.contains('\n'), "{note}");
            for part in ["cycle 2/3", "check run 2 ", verdict.1, "Evidence result:"] {
                assert!(note.contains(part), "{note}");
            }
        }
        push(&world, NEXT_HEAD);
        let passed = altered(3, VERIFIED, json!({"headSha": NEXT_HEAD}));
        world.facts().checks.push(passed);
        passes(&world, &engine, 2);
        assert_eq!(world.alerts(), ["ready_for_founder"]);
        let cycle = cycle(&world, &engine);
        assert_eq!(
            (&cycle["state"], &cycle["details"]["cycle"]),
            (&json!("done"), &json!(2))
        );
        let history = cycle["details"]["history"].as_array().unwrap();
        let reasons: Vec<_> = history.iter().map(|entry| &entry["reason_code"]).collect();
        assert_eq!(reasons, [verdict.1, "verified_improvement"]);
    }
}

#[test]
fn a_defect_of_the_head_resumes_the_lane_without_a_judge() {
    for reason in [
        "regression",
        "response_mismatch",
        "arm_http_error",
        "envelope_invalid",
    ] {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(proof(2, ("failure", reason)));
        report_failed_check(&world);
        passes(&world, &engine, 2);
        assert_eq!((world.wakes(), resumes(&world)), (0, 1), "{reason}");
        assert!(world.alerts().is_empty(), "{reason}");
    }
}

#[test]
fn a_proof_that_no_lane_can_answer_is_held_once() {
    let unreadable = |summary: &str| proof_with(2, "failure", summary.to_owned());
    let good = summary(&receipt(2, REGRESSION));
    let neutral = |reason: &str| proof(2, ("neutral", reason));
    let mut rows: Vec<(&str, Value)> = [
        "inputs_changed",
        "not_reproduced",
        "arm_http_error",
        "envelope_invalid",
        "arm_start_failed",
        "unresolved_parameter",
        "disallowed_paths",
        "incomplete_diff",
        "retry_exhausted",
        "unknown",
    ]
    .map(|reason| ("extra_check_failed", neutral(reason)))
    .into();
    rows.push(("extra_check_stale_base", neutral("stale_base")));
    let mut contradicted = proof(2, VERIFIED);
    contradicted["conclusion"] = json!("failure");
    for corrupt in [
        contradicted,
        unreadable("no receipt"),
        unreadable(&format!("{good}{good}")),
        unreadable(&good.replace("\n-->", "")),
        unreadable(&good.replace("\n-->", " {}\n-->")),
        unreadable(&format!("{good}more")),
        unreadable(&good.replace("proof:v2", "proof:v1")),
        altered(2, REGRESSION, json!({"schemaVersion": 3})),
        altered(2, REGRESSION, json!({"runId": ""})),
        altered(2, REGRESSION, json!({"repo": "acme/other"})),
    ] {
        rows.push(("extra_check_failed", corrupt));
    }
    for (reason, run) in rows {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(run.clone());
        report_failed_check(&world);
        passes(&world, &engine, 2);
        assert_eq!(alert_reasons(&world), [reason], "{run}");
        assert!(held(&world, &engine), "{run}");
        assert_eq!((world.wakes(), resumes(&world)), (0, 0), "{run}");
        let cycles = &inspected(&world, &engine)["extra_check_cycles"];
        assert_eq!(cycles, &json!([]), "{run}: no cycle is used");
    }
}

#[test]
fn a_proof_of_other_facts_is_pending_and_ends_an_earlier_handoff() {
    for fields in [
        json!({"baseSha": NEXT_BASE}),
        json!({"headSha": NEXT_HEAD}),
        json!({"pr": PR + 1}),
        json!({"issue": ISSUE + 1}),
        json!({"caseId": "other_case"}),
        json!({"conclusion": "neutral", "reasonCode": "superseded"}),
    ] {
        let (world, engine) = cycling_world(3);
        let mut other = altered(2, VERIFIED, fields.clone());
        if fields["reasonCode"] == "superseded" {
            other["conclusion"] = json!("neutral");
        }
        world.facts().checks.push(other);
        world.pass(&engine).unwrap();
        assert!(world.alerts().is_empty(), "{fields}");
        world.clock.advance(599);
        world.pass(&engine).unwrap();
        assert!(world.alerts().is_empty(), "{fields}");
        world.clock.advance(1);
        passes(&world, &engine, 2);
        assert_eq!(
            alert_reasons(&world),
            ["extra_check_pending_timeout"],
            "{fields}"
        );
        assert_eq!((world.wakes(), resumes(&world)), (0, 0), "{fields}");
    }

    let (world, engine) = cycling_world(3);
    world.facts().checks.push(proof(2, VERIFIED));
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
    world.clock.advance(5_000);
    world.facts().pulls.get_mut(&PR).unwrap()["base"]["sha"] = json!(NEXT_BASE);
    world.pass(&engine).unwrap();
    let state = |engine: &Engine| inspected(&world, engine)["recent_handoffs"][0]["state"].clone();
    assert_eq!(
        state(&engine),
        "invalidated",
        "the timer starts again with the base"
    );
    let replaced = altered(3, VERIFIED, json!({"baseSha": NEXT_BASE}));
    world.facts().checks.push(replaced);
    world.pass(&engine).unwrap();
    assert_eq!(state(&engine), "ready_for_founder");
    world.facts().pulls.get_mut(&PR).unwrap()["base"] = json!({"ref": "main"});
    world.pass(&engine).unwrap();
    assert_eq!(
        state(&engine),
        "invalidated",
        "an unknown base matches nothing"
    );
}

#[test]
fn a_stale_base_uses_no_cycle_and_ends_with_a_proof_of_the_new_head() {
    let (world, engine) = cycling_world(2);
    world.facts().checks.push(proof(2, STALE));
    passes(&world, &engine, 2);
    push(&world, NEXT_HEAD);
    let slower = altered(3, REGRESSION, json!({"headSha": NEXT_HEAD}));
    world.facts().checks.push(slower);
    world.pass(&engine).unwrap();
    assert_eq!(resumes(&world), 1, "the first cycle was not used");
    assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1);
    push(&world, LAST_HEAD);
    let passed = altered(4, VERIFIED, json!({"headSha": LAST_HEAD}));
    world.facts().checks.push(passed);
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["needs_decision", "ready_for_founder"]);
    assert_eq!(alert_reasons(&world), ["extra_check_stale_base"]);
}

#[test]
fn a_cycle_waits_for_every_guard_of_admission() {
    let same: FactsChange = |_| {};
    for (name, block, release, alerts) in [
        (
            "pause",
            (|f| f.paused = true) as FactsChange,
            (|f| f.paused = false) as FactsChange,
            0,
        ),
        (
            "another armed pull request",
            |f| {
                let mut armed = f.pulls[&PR].clone();
                armed["number"] = json!(PR + 1);
                armed["auto_merge"] = json!({});
                f.pulls.insert(PR + 1, armed);
            },
            |f| {
                f.pulls.remove(&(PR + 1));
            },
            1,
        ),
        (
            "inactive episode",
            |f| f.episode["active"] = json!(false),
            |f| f.episode["active"] = json!(true),
            1,
        ),
        (
            "unknown mergeability",
            |f| f.pulls.get_mut(&PR).unwrap()["mergeable"] = Value::Null,
            |f| f.pulls.get_mut(&PR).unwrap()["mergeable"] = json!(true),
            0,
        ),
        (
            "running review",
            |f| f.checks[0]["status"] = json!("in_progress"),
            |f| f.checks[0]["status"] = json!("completed"),
            0,
        ),
        (
            "reviews of other pull requests",
            |f| {
                for job in ["a", "b"] {
                    f.review(job, "running");
                    f.reviews.last_mut().unwrap()["pr"] = json!(PR + 1);
                }
            },
            |f| f.reviews.clear(),
            0,
        ),
        ("refused start", |f| f.refusals = 1, same, 0),
    ] {
        if name != "refused start" {
            a_refinement_waits(name, (block, release), alerts);
        }
        let (world, engine) = cycling_world(2);
        world.facts().checks.push(proof(2, REGRESSION));
        block(&mut world.facts());
        world.pass(&engine).unwrap();
        let running = world.facts().lanes[0]["state"] == "running";
        assert!(!running, "{name}");
        assert_eq!(world.alerts().len(), alerts, "{name}");
        release(&mut world.facts());
        world.pass(&engine).unwrap();
        assert_eq!(world.facts().lanes[0]["state"], "running", "{name}");
        assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1, "{name}");
        assert_eq!(world.alerts().len(), alerts, "{name}");
    }
}

fn a_refinement_waits(name: &str, (block, release): (FactsChange, FactsChange), alerts: usize) {
    let (world, engine) = cycling_world(2);
    world.facts().checks.push(proof(2, NO_GAIN));
    block(&mut world.facts());
    passes(&world, &engine, 2);
    assert_eq!((world.wakes(), live_applies(&world)), (0, 0), "{name}");
    release(&mut world.facts());
    passes(&world, &engine, 2);
    assert_eq!((world.wakes(), live_applies(&world)), (2, 1), "{name}");
    assert_eq!(resumes(&world), 1, "{name}");
    assert_eq!(world.alerts().len(), alerts, "{name}");
}

#[test]
fn other_failed_checks_come_before_the_proof() {
    let (world, engine) = cycling_world(3);
    world.facts().checks[1] = check("check", 5, "failure");
    world.facts().checks.push(proof(2, NO_GAIN));
    report_failed_check(&world);
    world.pass(&engine).unwrap();
    assert_eq!(roles(&world), [JudgeRole::Wake]);
    let context = world.judge.asked.lock().unwrap()[0].1.to_string();
    assert!(!context.contains(PROOF), "{context}");
    assert_eq!(resumes(&world), 1);
    let cycles = &inspected(&world, &engine)["extra_check_cycles"];
    assert_eq!(cycles, &json!([]));
}

#[test]
fn a_head_that_moves_while_it_is_judged_applies_nothing_and_uses_no_cycle() {
    for moves_at in [JudgeRole::Drafter, JudgeRole::Verifier] {
        let (world, engine) = cycling_world(2);
        world.facts().checks.push(proof(2, NO_GAIN));
        let facts = Arc::clone(&world.facts);
        world.answer(move |request| {
            if request.role == moves_at {
                let mut facts = facts.lock().unwrap();
                move_head(&mut facts, NEXT_HEAD);
                facts.checks.truncate(2);
            }
            Ok(match request.role {
                JudgeRole::Drafter => json!({"draft_markdown": revised()}),
                _ => crate::support::pass_verdict(),
            })
        });
        passes(&world, &engine, 2);
        assert_eq!((live_applies(&world), resumes(&world)), (0, 0));
        assert!(world.alerts().is_empty());

        let slower = altered(3, REGRESSION, json!({"headSha": NEXT_HEAD}));
        world.facts().checks.push(slower);
        world.pass(&engine).unwrap();
        assert_eq!(resumes(&world), 1);
        let report = inspected(&world, &engine);
        assert_eq!(report["extra_check_cycles"][0]["details"]["cycle"], 1);
        assert_eq!(
            report["active_work"],
            json!([]),
            "the old refinement is closed"
        );
    }
}

#[test]
fn a_base_that_moves_while_it_is_judged_applies_nothing_and_uses_no_cycle() {
    for moved in [
        json!({"ref": "main", "sha": NEXT_BASE}),
        json!({"ref": "main"}),
    ] {
        for moves_at in [JudgeRole::Drafter, JudgeRole::Verifier] {
            let (world, engine) = cycling_world(2);
            world.facts().checks.push(proof(2, NO_GAIN));
            let (facts, base) = (Arc::clone(&world.facts), moved.clone());
            world.answer(move |request| {
                if request.role == moves_at {
                    facts.lock().unwrap().pulls.get_mut(&PR).unwrap()["base"] = base.clone();
                }
                Ok(match request.role {
                    JudgeRole::Drafter => json!({"draft_markdown": revised()}),
                    _ => crate::support::pass_verdict(),
                })
            });
            world.pass(&engine).unwrap();
            assert_eq!(world.wakes(), 2, "{moved}");
            assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1);
            passes(&world, &engine, 2);
            assert_eq!((world.wakes(), live_applies(&world)), (2, 0), "{moved}");
            assert_eq!(resumes(&world), 0, "{moved}");
            assert!(world.alerts().is_empty(), "{moved}");
            assert_eq!(open_refinements(&world), 1, "{moved}: no other proof came");

            world.facts().pulls.get_mut(&PR).unwrap()["base"] =
                json!({"ref": "main", "sha": NEXT_BASE});
            let slower = altered(3, REGRESSION, json!({"baseSha": NEXT_BASE}));
            world.facts().checks.push(slower);
            world.pass(&engine).unwrap();
            assert_eq!(resumes(&world), 1, "{moved}");
            assert_eq!((live_applies(&world), open_refinements(&world)), (0, 0));
            assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1);
        }
    }
}

/// The refinements of cycles that are neither done nor failed.
fn open_refinements(world: &World) -> i64 {
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let open = "SELECT count(*) FROM pending_work
        WHERE work_key GLOB 'refine_cycle:*' AND state IN ('active', 'verified')";
    conn.query_row(open, [], |row| row.get(0)).unwrap()
}

/// A refinement whose drafter failed once and that waits for its retry.
fn waiting_refinement() -> (World, Engine) {
    let (world, engine) = cycling_world(3);
    world.facts().checks.push(proof(2, NO_GAIN));
    world.answer(|_| Err(JudgeError::TimedOut));
    world.pass(&engine).unwrap();
    assert_eq!(open_refinements(&world), 1);
    let active = &inspected(&world, &engine)["active_work"];
    assert_eq!(active.as_array().unwrap().len(), 1);
    (world, engine)
}

#[test]
fn a_waiting_refinement_ends_with_its_proof_and_not_before() {
    type Change = fn(&World);
    let cases: [(&str, Change, &[&str], i64); 8] = [
        (
            "pass",
            |world| world.facts().checks.push(proof(3, VERIFIED)),
            &["ready_for_founder"],
            0,
        ),
        (
            "defect",
            |world| world.facts().checks.push(proof(3, REGRESSION)),
            &[],
            0,
        ),
        (
            "review rounds",
            |world| {
                for round in 0..4 {
                    world.facts().review(&format!("r{round}"), "completed");
                }
            },
            &["budget_exhausted"],
            0,
        ),
        (
            "foreign lane",
            |world| world.facts().lanes[0]["attempt_id"] = json!("foreign"),
            &["needs_decision"],
            0,
        ),
        (
            "stale base",
            |world| world.facts().checks.push(proof(3, STALE)),
            &["needs_decision"],
            1,
        ),
        (
            "corrupt run",
            |world| {
                let run = proof_with(3, "failure", "no receipt".to_owned());
                world.facts().checks.push(run);
            },
            &["needs_decision"],
            1,
        ),
        (
            "superseded",
            |world| {
                world
                    .facts()
                    .checks
                    .push(proof(3, ("neutral", "superseded")))
            },
            &[],
            1,
        ),
        (
            "new head",
            |world| move_head(&mut world.facts(), NEXT_HEAD),
            &[],
            1,
        ),
    ];
    for (name, change, alerts, open) in cases {
        let (world, engine) = waiting_refinement();
        change(&world);
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts, "{name}");
        assert_eq!(open_refinements(&world), open, "{name}");
        let used = cycle(&world, &engine)["details"]["cycle"].clone();
        assert_eq!((used, live_applies(&world)), (json!(1), 0), "{name}");

        move_head(&mut world.facts(), LAST_HEAD);
        exit_lane(&world, LAST_HEAD);
        let passed = altered(4, VERIFIED, json!({"headSha": LAST_HEAD}));
        world.facts().checks.push(passed);
        world.pass(&engine).unwrap();
        assert_eq!(
            world.alerts().last().unwrap(),
            "ready_for_founder",
            "{name}"
        );
        assert_eq!(
            inspected(&world, &engine)["active_work"],
            json!([]),
            "{name}"
        );
        assert_eq!(open_refinements(&world), 0, "{name}");
    }
}

#[test]
fn a_pass_and_the_end_of_its_waiting_refinement_are_one_transaction() {
    let (world, engine) = waiting_refinement();
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let block = "CREATE TRIGGER crash BEFORE UPDATE ON pending_work
        WHEN new.work_key GLOB 'extra_check_cycle:*' AND new.state = 'done'
        BEGIN SELECT RAISE(ABORT, 'crash'); END";
    conn.execute_batch(block).unwrap();
    world.facts().checks.push(proof(3, VERIFIED));
    assert!(world.pass(&engine).is_err());
    assert_eq!(open_refinements(&world), 1);
    conn.execute_batch("DROP TRIGGER crash").unwrap();
    let engine = world.restart(engine);
    world.pass(&engine).unwrap();
    assert_eq!(open_refinements(&world), 0);
    assert_eq!(cycle(&world, &engine)["state"], "done");
    assert_eq!(world.alerts(), ["ready_for_founder"]);
}

#[test]
fn a_proof_that_counts_again_goes_on_with_its_waiting_refinement() {
    let (world, engine) = waiting_refinement();
    let set_base = |base: &str| {
        world.facts().pulls.get_mut(&PR).unwrap()["base"]["sha"] = json!(base);
    };
    set_base(NEXT_BASE);
    world.pass(&engine).unwrap();
    assert_eq!(open_refinements(&world), 1);
    set_base(MAIN);
    world.answer(refines);
    world.pass(&engine).unwrap();
    assert_eq!(world.wakes(), 1, "the retry still waits");
    world.clock.advance(300);
    world.facts().episode["expires_at"] = json!(NOW + 3_600);
    passes(&world, &engine, 2);
    assert_eq!((world.wakes(), live_applies(&world)), (3, 1));
    assert_eq!((resumes(&world), open_refinements(&world)), (1, 0));
    assert!(world.alerts().is_empty());
}

fn refines(request: &JudgeRequest) -> Result<Value, JudgeError> {
    Ok(match request.role {
        JudgeRole::Drafter => json!({"draft_markdown": revised()}),
        _ => crate::support::pass_verdict(),
    })
}

fn set_base(facts: &mut Facts, base: Value) {
    facts.pulls.get_mut(&PR).unwrap()["base"] = base;
}

#[test]
fn a_bad_poll_after_an_unrecorded_apply_repeats_neither_the_draft_nor_the_apply() {
    let main = || json!({"ref": "main", "sha": MAIN});
    let restore_base = move |facts: &mut Facts| set_base(facts, main());
    let restore_run = |facts: &mut Facts| {
        facts.checks.truncate(2);
        facts.checks.push(proof(2, NO_GAIN));
    };
    type Step = Box<dyn Fn(&mut Facts)>;
    let cases: [(&str, Step, Step, &[&str]); 6] = [
        (
            "missing base",
            Box::new(|f| set_base(f, json!({"ref": "main"}))),
            Box::new(restore_base),
            &[],
        ),
        (
            "missing run",
            Box::new(|f| f.checks.truncate(2)),
            Box::new(restore_run),
            &[],
        ),
        (
            "corrupt run",
            Box::new(|f| f.checks[2]["output"] = Value::Null),
            Box::new(restore_run),
            &["needs_decision"],
        ),
        (
            "missing pull request",
            Box::new(|f| f.pulls_unlisted = true),
            Box::new(|f| f.pulls_unlisted = false),
            &[],
        ),
        (
            "older run that calls for a cycle",
            Box::new(|f| {
                set_base(f, json!({"ref": "main", "sha": NEXT_BASE}));
                f.checks
                    .push(altered(1, NO_GAIN, json!({"baseSha": NEXT_BASE})));
            }),
            Box::new(restore_base),
            &[],
        ),
        (
            "older run that passes",
            Box::new(|f| {
                set_base(f, json!({"ref": "main", "sha": NEXT_BASE}));
                f.checks
                    .push(altered(1, VERIFIED, json!({"baseSha": NEXT_BASE})));
            }),
            Box::new(restore_base),
            &["ready_for_founder"],
        ),
    ];
    for (name, spoil, restore, alerts) in cases {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(proof(2, NO_GAIN));
        crash_after_apply(&world, &engine);
        let engine = world.restart(engine);
        spoil(&mut world.facts());
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts, "{name}");
        assert_eq!(
            (open_refinements(&world), resumes(&world)),
            (1, 0),
            "{name}"
        );
        restore(&mut world.facts());
        passes(&world, &engine, 3);
        assert_eq!((world.wakes(), live_applies(&world)), (2, 1), "{name}");
        assert_eq!(
            (resumes(&world), open_refinements(&world)),
            (1, 0),
            "{name}"
        );
        assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1, "{name}");
        assert_eq!(world.alerts(), alerts, "{name}");
    }
}

/// `foremand` applies the draft, and the record of that is lost.
fn crash_after_apply(world: &World, engine: &Engine) {
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let block = "CREATE TRIGGER crash BEFORE UPDATE ON pending_work
        WHEN new.work_key GLOB 'refine_cycle:*' AND new.state = 'done'
        BEGIN SELECT RAISE(ABORT, 'crash'); END";
    conn.execute_batch(block).unwrap();
    assert!(world.pass(engine).is_err());
    conn.execute_batch("DROP TRIGGER crash").unwrap();
    assert_eq!(live_applies(world), 1);
}

#[test]
fn a_restart_after_the_apply_resumes_the_lane_without_another_draft() {
    for is_recorded in [true, false] {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(proof(2, NO_GAIN));
        if is_recorded {
            world.pass(&engine).unwrap();
        } else {
            crash_after_apply(&world, &engine);
        }
        assert_eq!((live_applies(&world), resumes(&world)), (1, 0));
        let engine = world.restart(engine);
        passes(&world, &engine, 2);
        assert_eq!(
            (world.wakes(), live_applies(&world)),
            (2, 1),
            "{is_recorded}"
        );
        assert_eq!(resumes(&world), 1, "{is_recorded}");
        let details = &cycle(&world, &engine)["details"];
        assert_eq!(details["phase"], "awaiting_new_head");
        let revision = crate::daemon::issue_revision(&world);
        assert_eq!(details["post_apply_revision"], json!(revision));
        assert_ne!(details["draft_revision"], json!(revision));
        assert!(world.alerts().is_empty());
    }
}

#[test]
fn a_resume_without_an_answer_is_reconciled_before_another_one() {
    let (world, engine) = cycling_world(3);
    world.facts().checks.push(proof(2, REGRESSION));
    world.facts().launch = Launch::StartsSilently;
    world.pass(&engine).unwrap();
    let engine = world.restart(engine);
    passes(&world, &engine, 2);
    assert_eq!(resumes(&world), 1, "the lane runs");
    exit_lane(&world, "2027-01-15T09:00:00Z");
    let engine = world.restart(engine);
    passes(&world, &engine, 3);
    assert_eq!(resumes(&world), 1, "the lane ran and pushed nothing");
    assert_eq!(alert_reasons(&world), ["extra_check_failed"]);

    let (world, engine) = cycling_world(3);
    world.facts().checks.push(proof(2, REGRESSION));
    world.facts().launch = Launch::Vanishes;
    world.pass(&engine).unwrap();
    world.facts().launch = Launch::Answers;
    let engine = world.restart(engine);
    passes(&world, &engine, 3);
    assert_eq!(resumes(&world), 2, "the lane never started");
    assert_eq!(cycle(&world, &engine)["details"]["cycle"], 1);
    assert!(world.alerts().is_empty());
}

#[test]
fn a_lane_that_stops_without_a_new_head_is_held_once() {
    let (world, engine) = cycling_world(4);
    world.facts().checks.push(proof(2, REGRESSION));
    world.pass(&engine).unwrap();
    exit_lane(&world, "2027-01-15T09:00:00Z");
    passes(&world, &engine, 2);
    let engine = world.restart(engine);
    passes(&world, &engine, 2);
    world.facts().checks.push(proof(3, REGRESSION));
    passes(&world, &engine, 2);
    assert_eq!(resumes(&world), 1);
    assert_eq!(alert_reasons(&world), ["extra_check_failed"]);
    assert!(held(&world, &engine));
    let stopped = cycle(&world, &engine);
    assert_eq!(stopped["state"], "failed");
    assert_eq!(stopped["details"]["cycle"], 1);
}

#[test]
fn cycles_end_once_at_their_limit_until_a_proof_passes() {
    let (world, engine) = cycling_world(2);
    world.facts().checks.push(proof(2, REGRESSION));
    world.pass(&engine).unwrap();
    push(&world, NEXT_HEAD);
    let slower = altered(3, NO_GAIN, json!({"headSha": NEXT_HEAD}));
    world.facts().checks.push(slower);
    passes(&world, &engine, 3);
    let engine = world.restart(engine);
    passes(&world, &engine, 2);
    assert_eq!((world.wakes(), resumes(&world)), (0, 1));
    assert_eq!(world.alerts(), ["budget_exhausted"]);
    assert_eq!(alert_reasons(&world), ["extra_check_cycles_exhausted"]);
    let report = inspected(&world, &engine);
    let details = &report["extra_check_cycles"][0]["details"];
    assert_eq!(
        (&details["cycle"], &details["max_cycles"]),
        (&json!(2), &json!(2))
    );
    assert_eq!(
        details["terminal_hold"]["reason"],
        "extra_check_cycles_exhausted"
    );
    let handoff = &report["recent_handoffs"][0];
    assert_eq!(handoff["hold_reason"], "extra_check_cycles_exhausted");

    let passed = altered(4, VERIFIED, json!({"headSha": NEXT_HEAD}));
    world.facts().checks.push(passed);
    passes(&world, &engine, 2);
    assert_eq!(world.alerts(), ["budget_exhausted", "ready_for_founder"]);
    let done = cycle(&world, &engine);
    assert_eq!(done["state"], "done");
    assert!(done["details"]["terminal_hold"].is_null());
}

#[test]
fn an_older_pass_does_not_count_while_a_newer_run_of_its_head_and_base_is_missing() {
    for (max_cycles, state, alerts, open) in [
        (1, "failed", &["budget_exhausted"][..], 0),
        (3, "active", &[][..], 1),
    ] {
        let (world, engine) = cycling_world(max_cycles);
        world.answer(|_| Err(JudgeError::TimedOut));
        let runs = [proof(2, VERIFIED), proof(3, NO_GAIN)];
        world.facts().checks.extend(runs);
        world.pass(&engine).unwrap();
        let before = cycle(&world, &engine);
        assert_eq!(before["state"], state);
        assert_eq!(before["details"]["pending_proof"]["check_run_id"], 3);

        let engine = world.restart(engine);
        let missing = world.facts().checks.pop().unwrap();
        passes(&world, &engine, 2);
        assert_eq!(world.alerts(), alerts, "{state}");
        assert_eq!(cycle(&world, &engine), before, "{state}");
        assert_eq!(open_refinements(&world), open, "{state}");
        let handoff = world.rt.block_on(engine.state().handoff(PR, HEAD)).unwrap();
        assert_ne!(handoff, Some(HandoffState::ReadyForFounder), "{state}");

        world.facts().checks.push(missing);
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), alerts, "{state}");
        assert_eq!(cycle(&world, &engine), before, "{state}");

        world.facts().checks.push(proof(4, VERIFIED));
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), [alerts, &["ready_for_founder"]].concat());
        let after = cycle(&world, &engine);
        assert_eq!(after["state"], "done", "{state}");
        assert!(after["details"]["terminal_hold"].is_null(), "{state}");
        assert_eq!(open_refinements(&world), 0, "{state}");
    }
}

#[test]
fn a_refinement_that_ends_holds_its_cycle_with_one_alert() {
    type Arrange = fn(&mut World);
    let same: Arrange = |_| {};
    let asks = format!("{DRAFT}\n## Open questions\n\n- Founder call: add an index?\n");
    let gated = verdict(json!({"touches": ["db/migrations/2.sql"]}));
    let revise = verdict(json!({"verdict": "revise",
        "findings": [{"quote": "q", "evidence": "e", "correction": "c"}]}));
    let pass = crate::support::pass_verdict;
    let refuse: Arrange = |world| {
        world.facts().preview_refusals = [json!({"reasons": ["needs: decision"]})].into();
    };
    let one_round: Arrange = |world| world.budgets["max_refine_rounds"] = json!(1);
    let few_wakes: Arrange = |world| world.budgets["max_wakes_per_issue"] = json!(2);
    for (reason, arrange, draft, answer) in [
        ("founder_questions", same, asks, pass()),
        ("gated_touches", same, revised(), gated),
        ("revisions_exhausted", one_round, revised(), revise),
        ("preview_refused", refuse, revised(), pass()),
        ("wakes_exhausted", few_wakes, revised(), pass()),
    ] {
        let (mut world, engine) = cycling_world(3);
        arrange(&mut world);
        let engine = world.restart(engine);
        world.facts().checks.push(proof(2, NO_GAIN));
        world.answer(move |request| {
            Ok(match request.role {
                JudgeRole::Drafter => json!({"draft_markdown": draft}),
                _ => answer.clone(),
            })
        });
        passes(&world, &engine, 2);
        let asked = world.wakes();
        world.facts().checks.push(proof(3, NO_GAIN));
        let engine = world.restart(engine);
        passes(&world, &engine, 2);
        assert_eq!(
            world.wakes(),
            asked,
            "{reason}: the same spec is not judged again"
        );
        assert_eq!((live_applies(&world), resumes(&world)), (0, 0), "{reason}");
        assert_eq!(alert_reasons(&world), [reason]);
        assert!(held(&world, &engine), "{reason}");
        let ended = &inspected(&world, &engine)["terminal_work"];
        assert_eq!(ended[0]["details"]["hold_reason"], reason);
    }
}

#[test]
fn a_cycle_that_cannot_resume_its_lane_is_held_with_one_alert() {
    type Arrange = fn(&mut World);
    let cases: [(&str, Arrange); 4] = [
        ("review_rounds_exhausted", |world| {
            for round in 0..4 {
                world.facts().review(&format!("r{round}"), "completed");
            }
        }),
        ("lane_attempts_exhausted", |world| {
            world.budgets["max_lane_attempts_per_issue"] = json!(1);
        }),
        ("resume_refused", |world| {
            world.facts().refusals = 1;
            world.facts().refusal_code = "forbidden";
        }),
        ("extra_check_failed", |world| {
            world.facts().lanes[0]["attempt_id"] = json!("foreign");
        }),
    ];
    for (reason, arrange) in cases {
        let (mut world, engine) = cycling_world(3);
        arrange(&mut world);
        let engine = world.restart(engine);
        world.facts().checks.push(proof(2, REGRESSION));
        passes(&world, &engine, 3);
        assert_eq!(alert_reasons(&world), [reason]);
        assert!(held(&world, &engine), "{reason}");
    }
}

#[test]
fn a_receipt_counts_only_if_its_whole_summary_can_be_read() {
    let good = summary(&receipt(2, VERIFIED));
    let filled = |length: usize| format!("{}{good}", "x".repeat(length - good.len()));
    let second = format!("{good}{}{good}", " ".repeat(8_192 - good.len()));
    for (name, summary, status) in [
        ("6,000 bytes", filled(6_000), "ready_for_founder"),
        ("the limit", filled(8_192), "ready_for_founder"),
        ("one byte more", filled(8_193), "needs_decision"),
        ("a second receipt after the limit", second, "needs_decision"),
    ] {
        let (world, engine) = cycling_world(3);
        world.facts().checks.push(proof_with(2, "success", summary));
        passes(&world, &engine, 2);
        assert_eq!(world.alerts(), [status], "{name}");
        if status == "needs_decision" {
            assert_eq!(alert_reasons(&world), ["extra_check_failed"], "{name}");
            assert!(held(&world, &engine), "{name}");
        }
    }
}

#[test]
fn a_corrupt_run_holds_even_below_a_run_of_another_base() {
    let obsolete = || altered(4, VERIFIED, json!({"baseSha": NEXT_BASE}));
    let mut corrupt = proof(3, VERIFIED);
    corrupt["conclusion"] = json!("failure");
    for (runs, status) in [
        (
            vec![obsolete(), corrupt, proof(2, VERIFIED)],
            "needs_decision",
        ),
        (vec![obsolete(), proof(2, VERIFIED)], "ready_for_founder"),
    ] {
        let (world, engine) = cycling_world(3);
        world.facts().checks.extend(runs);
        world.pass(&engine).unwrap();
        assert_eq!(world.alerts(), [status]);
    }
}

#[test]
fn a_cycle_record_that_cannot_be_read_is_held() {
    let (world, engine) = cycling_world(3);
    world.facts().checks.push(proof(2, REGRESSION));
    let conn = rusqlite::Connection::open(world.config().database()).unwrap();
    let row = "INSERT INTO pending_work VALUES (?1, ?2, 'active', '{\"v\":2}', 1)";
    conn.execute(row, (format!("extra_check_cycle:{PR}"), ISSUE as i64))
        .unwrap();
    passes(&world, &engine, 2);
    assert_eq!(alert_reasons(&world), ["corrupt_work"]);
    assert_eq!(resumes(&world), 0);
    assert_eq!(cycle(&world, &engine)["details_available"], false);
}
