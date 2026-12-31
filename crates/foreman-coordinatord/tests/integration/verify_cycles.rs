//! Cycles of a lane that answers `foreman-verify-receipt:v1`, and the guidance of its judges.

use foreman_coordinatord::judge::JudgeRole;
use foreman_test_support::git;
use serde_json::{Value, json};

use crate::daemon::{PROOF, PROOF_APP, alert_reasons, handed_back, inspected, live_applies, roles};
use crate::support::{DRAFT, HEAD, ISSUE, MAIN, PR, REPO, World, check, pass_verdict};

const GUIDANCE: &str = ".github/guidance.md";
const NEXT_HEAD: &str = "2222222222222222222222222222222222222222";
const LAST_HEAD: &str = "3333333333333333333333333333333333333333";

fn cycling_world(guidance_path: &str) -> World {
    let mut world = World::new();
    world.extra_checks = json!([{"name": PROOF, "app_id": PROOF_APP, "pending_timeout_secs": 600,
        "cycles": {"format": "foreman_v1", "guidance_path": guidance_path}}]);
    world.budgets["max_lane_attempts_per_issue"] = json!(5);
    mirror(&world);
    world
}

fn mirror(world: &World) {
    let work = world.dir.path().join("work");
    std::fs::create_dir_all(work.join(".github")).unwrap();
    git(&work, &["init", "--quiet"]);
    std::fs::write(work.join(GUIDANCE), "rules").unwrap();
    std::fs::write(work.join("run.sh"), "rules").unwrap();
    std::os::unix::fs::symlink("guidance.md", work.join(".github/link.md")).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["update-index", "--chmod=+x", "run.sh"]);
    git(&work, &["commit", "--quiet", "-m", "main"]);
    let bare = format!("../mirrors/{REPO}.git");
    git(&work, &["clone", "--quiet", "--bare", ".", &bare]);
    world.facts().main = git(&work, &["rev-parse", "HEAD"]);
    world.facts().mirrors_dir = world.dir.path().to_owned();
}

fn proof(id: u64, head: &str, (conclusion, outcome): (&str, &str)) -> Value {
    let receipt = json!({
        "schema_version": 1, "repo": REPO, "pr": PR, "issue": ISSUE,
        "case_id": "store_listing_page", "base_sha": MAIN, "head_sha": head,
        "run_id": format!("e2e-run-{id}"), "conclusion": conclusion, "outcome": outcome,
        "reason_code": "assertion_failed", "evidence": {"failed_assertions": [id]},
    });
    let mut proof = check(PROOF, PROOF_APP, conclusion);
    proof["id"] = json!(id);
    let summary = format!("text\n\n<!-- foreman-verify-receipt:v1\n{receipt}\n-->\n");
    proof["output"] = json!({"title": "t", "summary": summary});
    proof
}

/// The resumed lane pushes `head`, which gets a proof, and exits.
fn push(world: &World, id: u64, head: &str, verdict: (&str, &str)) {
    let mut facts = world.facts();
    let pull = facts.pulls.get_mut(&PR).unwrap();
    pull["head"]["sha"] = json!(head);
    pull["body"] = json!(format!(
        "## Checks\n\nEvidence result: pass {head} pnpm test:changed\n"
    ));
    facts.checks.truncate(2);
    facts.checks.push(proof(id, head, verdict));
    let lane = facts.lanes.last_mut().unwrap();
    lane["state"] = json!("exited");
    lane["ended_at"] = json!(head);
}

#[test]
fn a_lane_resumes_then_its_issue_is_refined_again_until_its_proof_passes() {
    let world = cycling_world(GUIDANCE);
    world.answer(|request| {
        assert!(!request.prompt().contains("perf_cycle"));
        Ok(match request.role {
            JudgeRole::Drafter => json!({"draft_markdown": format!("{DRAFT}- Scope: retained.\n")}),
            _ => pass_verdict(),
        })
    });
    let engine = handed_back(&world);
    world.facts().pulls.get_mut(&PR).unwrap()["base"]["sha"] = json!(MAIN);
    push(&world, 2, HEAD, ("failure", "resume"));
    world.pass(&engine).unwrap();
    assert_eq!((world.wakes(), world.facts().count("resume")), (0, 1));

    push(&world, 3, NEXT_HEAD, ("failure", "rescope"));
    world.pass(&engine).unwrap();
    world.pass(&engine).unwrap();
    assert_eq!(roles(&world), [JudgeRole::Drafter, JudgeRole::Verifier]);
    for (role, context) in world.judge.asked.lock().unwrap().iter() {
        assert_eq!(context["guidance_path"], GUIDANCE, "{role:?}");
        let cycle = &context["verification_cycle"];
        assert_eq!(cycle["proof"]["run_id"], "e2e-run-3");
        assert_eq!(cycle["files"][0]["filename"], "web/server/listing.ts");
        let measured = &cycle["measurements"];
        assert_eq!(measured[0]["evidence"]["failed_assertions"], json!([2]));
        assert_eq!(measured[1]["evidence"]["failed_assertions"], json!([3]));
    }
    let resumes = world.facts().count("resume");
    assert_eq!((live_applies(&world), resumes), (1, 2));

    push(&world, 4, LAST_HEAD, ("success", "pass"));
    world.pass(&engine).unwrap();
    assert_eq!(world.alerts(), ["ready_for_founder"]);
    let cycle = &inspected(&world, &engine)["extra_check_cycles"][0];
    assert_eq!(cycle["details"]["cycle"], 3);
}

#[test]
fn the_first_refinement_waits_for_the_mirror_and_reads_only_a_regular_file() {
    for (path, is_read) in [
        (GUIDANCE, true),
        ("run.sh", true),
        (".github/link.md", false),
        (".github", false),
        (".github/missing.md", false),
    ] {
        let world = cycling_world(path);
        world.facts().candidates = vec![ISSUE];
        world.facts().mirrors_dir = "/nonexistent".into();
        let engine = world.started();
        world.pass(&engine).unwrap();
        assert_eq!((world.wakes(), world.alerts().len()), (0, 0), "{path}");
        world.facts().mirrors_dir = world.dir.path().to_owned();
        world.clock.advance(300);
        world.pass(&engine).unwrap();
        if is_read {
            assert_eq!(roles(&world), [JudgeRole::Drafter, JudgeRole::Verifier]);
            for (_, context) in world.judge.asked.lock().unwrap().iter() {
                assert_eq!(context["guidance_path"], path);
                assert!(context.get("verification_cycle").is_none());
            }
        } else {
            assert_eq!((world.wakes(), live_applies(&world)), (0, 0), "{path}");
            assert_eq!(alert_reasons(&world), ["corrupt_work"], "{path}");
        }
    }
}
