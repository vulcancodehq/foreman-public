import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { rows } from "../scripts/packaging/json-fields.ts";
import { planEnvironment } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { GATE } from "../scripts/macos-e2e/loopback/check-evidence.ts";
import {
  CI_CHECK,
  DASHBOARD_PAGE,
  LOOPBACK_CONTRACT,
} from "../scripts/macos-e2e/loopback/fixture-repository.ts";
import {
  CI_ACTOR,
  MAINTAINER,
  appActorOf,
} from "../scripts/macos-e2e/loopback/identities.ts";
import * as qa from "../scripts/macos-e2e/scenarios/loopback-visual-qa-v2.ts";
import { CI, GithubHarness, REVIEW } from "./support/fake-github.ts";
import { temporaryDirectory } from "./support/macos-e2e.ts";

const DRIVERS = resolve(import.meta.dirname, "../scripts/macos-e2e/drivers");
const PNG = Buffer.from("89504e470d0a1a0a", "hex");

test("the scripted vision blocks a large change of a real capture where it is", (t) => {
  const cwd = temporaryDirectory(t);

  const region = { x: 16, y: 32, width: 64, height: 48 };

  const measured = (ratio: number, regions: object[] = [region]) => ({
    diff_summary: { changed_ratio: ratio, regions },
  });

  for (const [input, capture, expected] of [
    [measured(0, []), PNG, []],
    [measured(1e-7), PNG, []],
    [measured(0.0033), PNG, []],
    [measured(0.15), PNG, [region]],
    [measured(1, [region, region]), PNG, [region, region]],
    [measured(1, []), PNG, undefined],
    [{ diff_summary: {} }, PNG, undefined],
    [measured(0), Buffer.from("no image"), undefined],
  ] as const) {
    writeFileSync(join(cwd, "input.json"), JSON.stringify(input));
    writeFileSync(join(cwd, "actual.png"), capture);
    const driver = [join(DRIVERS, "scripted-vision.ts")];
    const { status, stdout } = spawnSync(process.execPath, driver, { cwd });
    assert.equal(status === 0, expected !== undefined, JSON.stringify(input));
    if (!expected) continue;
    const reply = jsonRecord(JSON.parse(String(stdout)));
    const output = jsonRecord(reply.structured_output);
    const found = rows(output, "findings").map((entry) => entry.actual_region);
    assert.deepEqual([output.answered, found], [true, expected]);
  }
});

test("a rerun lists the failed run of the other suite too, and a repeated run replaces it", async (t) => {
  const { github, main, api } = await startChecks(t);
  const { checks } = github.product;

  const listed = async () => {
    const { body } = await api();
    const runs = Array.isArray(body.check_runs) ? body.check_runs : [];

    return runs.map((run) => jsonRecord(run).conclusion).join();
  };

  const run = (conclusion: string) => ({ name: CI, conclusion });

  checks.create(main, run("cancelled"), CI_ACTOR);
  checks.create(main, run("failure"), CI_ACTOR);
  assert.equal(await listed(), "failure");
  const { id } = checks.rerun(main, run("success"), CI_ACTOR);
  assert.equal(await listed(), "success,failure");
  assert.equal(checks.latest(main)[0]?.id, id);
  await github.webhooks.drain();
  assert.equal(github.webhooks.deliveries.at(-1)?.check, CI);
});

async function startChecks(t: Parameters<typeof GithubHarness.start>[0]) {
  const harness = await GithubHarness.start(t);
  const { github, main } = harness;

  const api = () =>
    harness.api("control_plane_token", ["GET", `commits/${main}/check-runs`]);

  return { github, main, api };
}

test("Visual QA is required only while the work runs, also when the work fails", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  const { protection } = product;

  const contract = async (sha: string) => {
    const path = `${sha}:.github/foreman.yml`;
    const blob = await product.git.resolve(path, "object");

    return (await product.git.blob(String(blob))).toString("utf8");
  };

  for (const fails of [false, true]) {
    let during = "";
    const work = qa.withRequiredGate({ github }, async (head) => {
      during = head;
      assert.equal(await product.branch("main"), head);
      assert.deepEqual(protection.requiredChecks, [REVIEW, CI_CHECK, GATE]);
      assert.match(
        await contract(head),
        /required_checks: \[Pair review, Fixture CI, Visual QA\]/,
      );
      if (fails) throw new Error("Synthetic failure");
    });
    await (fails ? assert.rejects(work, /Synthetic failure/) : work);
    const restored = String(await product.branch("main"));
    assert.ok(![main, during].includes(restored));
    assert.equal(await contract(restored), LOOPBACK_CONTRACT);
    assert.deepEqual(protection.requiredChecks, [REVIEW, CI]);
  }
});

test("a pull request is held by Visual QA only when nothing else is missing", async (t) => {
  const harness = await GithubHarness.start(t);
  const { product } = harness.github;
  product.protection.requiredChecks = [REVIEW, CI, GATE];
  const { number, head } = await harness.openPull("test/1-x", { a: "x" });
  const pull = product.pulls.get(number);

  const held = () => qa.heldByGate(harness, pull);

  const judge = (conclusion: string) =>
    product.createCheck(head, { name: GATE, conclusion }, appActorOf("qa"));

  await judge("failure");
  assert.equal(await held(), false);
  await harness.review(number, head, "APPROVE");
  await harness.passChecks(head);
  assert.equal(await held(), true);
  await judge("success");
  assert.equal(await held(), false);
  await judge("failure");
  await product.pulls.update(number, { state: "closed" }, MAINTAINER);
  assert.equal(await held(), false);
});

test("an unseen change keeps the page and only adds a comment on a new head", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  const page = "<!doctype html>\n<p>Draft release notes</p>\n";
  await product.createBranch("outside/x", main, MAINTAINER);
  const files = [{ path: DASHBOARD_PAGE, contents: Buffer.from(page) }];
  const change = { parent: main, files, message: "Add the page" };
  const headSha = await product.commit("outside/x", change, MAINTAINER);
  const pull = { headSha, headRef: "outside/x" };
  const head = await qa.pushUnseenChange({ github }, pull);
  assert.deepEqual(await product.git.parents(head), [headSha]);
  const blob = await product.git.resolve(`${head}:${DASHBOARD_PAGE}`, "object");
  const contents = String(await product.git.blob(String(blob)));
  assert.equal(contents, `${page}<!-- Unseen -->\n`);
});

test("main health counts only for its own commit, result and failed check", () => {
  const status = (completed: object | null, repo = FIXTURE_REPO) => ({
    repos: [{ repo, main_health: { last_completed: completed } }],
  });

  const red = (name: string) => ({
    commit: "a",
    status: "failed",
    incident: { checks: [{ name }] },
  });

  const green = { commit: "a", status: "passed", incident: null };
  for (const [shown, commit, expected, holds] of [
    [status(red(CI_CHECK)), "a", "failed", true],
    [status(red("Other")), "a", "failed", false],
    [status(red(CI_CHECK)), "b", "failed", false],
    [status(red(CI_CHECK)), "a", "passed", false],
    [status(green), "a", "passed", true],
    [status({ ...red(CI_CHECK), status: "passed" }), "a", "passed", false],
    [status(green, "acme/other"), "a", "passed", false],
    [status(null), "a", "passed", false],
    [{ repos: [{ repo: FIXTURE_REPO }] }, "a", "passed", false],
  ] as const)
    assert.equal(qa.isHealth(shown, [commit, expected]), holds);
});

test("no assessment of a head may begin before its approval, also within one second", async (t) => {
  let now = new Date("2026-01-02T10:00:00.100Z");
  const harness = await GithubHarness.start(t, { now: () => now });
  const { main } = harness;
  const { product } = harness.github;

  const publish = (conclusion: string, app: "qa" | "reviewer") =>
    product.createCheck(main, { name: REVIEW, conclusion }, appActorOf(app));

  await publish("success", "qa");
  await publish("failure", "reviewer");
  assert.equal(qa.approvedAtMs(harness, main), undefined);
  now = new Date("2026-01-02T10:00:00.950Z");
  await publish("success", "reviewer");
  const approvedAt = qa.approvedAtMs(harness, main);
  assert.equal(approvedAt, now.getTime());
  now = new Date("2026-01-02T10:00:05.000Z");
  await publish("success", "reviewer");
  assert.equal(qa.approvedAtMs(harness, main), approvedAt);

  for (const [started, approved, holds] of [
    [[approvedAt, approvedAt + 9_000], approvedAt, true],
    [[approvedAt - 850], approvedAt, false],
    [[approvedAt - 850, approvedAt + 9_000], approvedAt, false],
    [[approvedAt], undefined, false],
    [[undefined], approvedAt, false],
    [[], approvedAt, false],
  ] as const) {
    const runs = started.map((at) => ({ started_at_ms: at }));
    assert.equal(qa.beganAfter(runs, approved), holds);
  }
});

test("only a failed verdict of the vision model is a rejection", () => {
  for (const [verdict, invoked, conclusion, holds] of [
    ["failed", true, "failure", true],
    ["inconclusive", true, "action_required", false],
    ["inconclusive", true, "failure", false],
    ["failed", true, "action_required", false],
    ["failed", false, "failure", false],
    ["failed", true, undefined, false],
  ] as const) {
    const result_json = JSON.stringify({ vision_invoked: invoked });
    assert.equal(qa.isRejection({ verdict, result_json }, conclusion), holds);
  }
});

test("a reused pass counts only without vision", () => {
  const first = { run_id: "qa-1", actual_screenshot_sha256: "s" };
  const reused = {
    ...first,
    run_id: "qa-2",
    reused_from_run: "qa-1",
    verdict: "passed",
    result_json: '{"vision_invoked":false}',
  };
  for (const [change, holds] of [
    [{}, true],
    [{ result_json: '{"vision_invoked":true}' }, false],
    [{ reused_from_run: null }, false],
    [{ verdict: "inconclusive" }, false],
    [{ actual_screenshot_sha256: "other" }, false],
  ] as const)
    assert.equal(qa.reusesPass(first, { ...reused, ...change }), holds);
});

const FAKE_PAIR = String.raw`#!/bin/sh
printf '%s ' "$@" >> "$FAKE_CALLS"
echo >> "$FAKE_CALLS"
case "$1" in
  push) echo '{"oid":"fixed"}' ;;
  review) echo '{"job_id":"job","loop_id":"loop"}' ;;
  wait) echo '{"verdict":"approve"}' ;;
esac
`;

test("a lane repairs a rejected screen from its base, and asks for a CI fix only after CI", (t) => {
  const root = temporaryDirectory(t);
  for (const name of ["pair", "foreman"])
    writeFileSync(join(root, name), FAKE_PAIR, { mode: 0o755 });
  const module = JSON.stringify(join(DRIVERS, "implement-lane.ts"));
  const script = `await (await import(${module})).implement()`;
  for (const [check, isCiFix] of [
    [GATE, false],
    [CI_CHECK, true],
  ] as const) {
    const cwd = join(root, isCiFix ? "ci" : "qa");
    const calls = `${cwd}-calls`;
    const page = join(cwd, DASHBOARD_PAGE);
    mkdirSync(dirname(page), { recursive: true });

    const git = (...args: string[]) =>
      execFileSync("git", args, { cwd, encoding: "utf8" }).trim();

    const commit = (contents: string) => {
      writeFileSync(page, contents);
      git("add", "--all");
      git("commit", "--quiet", "--message=Synthetic");

      return git("rev-parse", "HEAD");
    };

    git("init", "--quiet");
    git("config", "user.name", "Synthetic");
    git("config", "user.email", "synthetic@example.invalid");
    git("config", "commit.gpgsign", "false");
    const base = commit("<li>Draft release notes</li>\n");
    const head = commit("<li>rejected</li>\n");
    const plan = planEnvironment({
      issue: 1,
      branch: "test/1-lane",
      file: DASHBOARD_PAGE,
      note: "n",
      after: "review",
      repairs: { pull: 7, head, base, check },
    }).split(/=(.*)/s);
    const env = {
      PATH: `${root}:${process.env.PATH ?? ""}`,
      FAKE_CALLS: calls,
      FOREMAN_E2E_REPO: FIXTURE_REPO,
      [String(plan[0])]: plan[1],
    };
    const args = ["--input-type=module", "--eval", script];
    const { status, stderr } = spawnSync(process.execPath, args, { cwd, env });
    assert.equal(status, 0, String(stderr).slice(-500));
    assert.equal(readFileSync(page, "utf8"), "<li>n after a failed check</li>");
    const called = readFileSync(calls, "utf8").split("\n");
    const review = called.find((call) => call.startsWith("review ")) ?? "";
    assert.match(review, /--head fixed /);
    assert.equal(review.includes("--scope ci-fix"), isCiFix, review);
    assert.equal(review.includes("--failed-check"), isCiFix, review);
  }
});
