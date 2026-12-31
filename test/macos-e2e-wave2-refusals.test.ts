import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { planEnvironment } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import { installRelay } from "../scripts/macos-e2e/lib/configure.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { labelOf } from "../scripts/macos-e2e/lib/layout.ts";
import {
  abortable,
  interruptCommands,
  type Executor,
} from "../scripts/macos-e2e/lib/process.ts";
import { bootOut } from "../scripts/macos-e2e/lib/services.ts";
import { checkNamed } from "../scripts/macos-e2e/loopback/check-evidence.ts";
import { temporarySettings } from "../scripts/macos-e2e/loopback/host-stage.ts";
import {
  CI_ACTOR,
  appActorOf,
} from "../scripts/macos-e2e/loopback/identities.ts";
import { WebhookSender } from "../scripts/macos-e2e/loopback/webhooks.ts";
import * as refusals from "../scripts/macos-e2e/scenarios/loopback-merge-refusals.ts";
import {
  CI,
  GithubHarness,
  REVIEW,
  bareRepository,
} from "./support/fake-github.ts";
import {
  FakeServices,
  HOST_UIDS,
  temporaryDirectory,
} from "./support/macos-e2e.ts";

const DRIVERS = resolve(import.meta.dirname, "../scripts/macos-e2e/drivers");
const MARKER = "FOREMAN_E2E_REVIEW=split-fail-once";
const CONCERNS = ["correctness failures", "security and", "compatibility and"];

test("a marked split review fails for one concern of its first round only", () => {
  const args = [join(DRIVERS, "scripted-reviewer.ts"), "--json-schema", "{}"];
  const approved = "approve,approve,approve";
  for (const [round, body, expected] of [
    [1, MARKER, "approve,failed,approve"],
    [2, MARKER, approved],
    [1, "", approved],
  ] as const) {
    const verdicts = CONCERNS.map((concern) => {
      const input = `Review PR #7 in ${FIXTURE_REPO} round ${String(round)}. You review one of three concerns: report only concrete ${concern}. ${body}`;
      const { status, stdout } = spawnSync(process.execPath, args, { input });
      if (status !== 0) return stdout.length === 0 ? "failed" : "answered";
      const reply = jsonRecord(JSON.parse(stdout.toString()));

      return jsonRecord(reply.structured_output).verdict;
    });
    assert.equal(verdicts.join(), expected);
  }
});

test("a spoofed review passes under another App, and arming counts only after the genuine one", async (t) => {
  for (const [steps, expected] of [
    ["review arm", true],
    ["arm review", false],
    ["review arm arm", false],
    ["arm", false],
  ] as const) {
    const harness = await GithubHarness.start(t);
    const { product } = harness.github;
    const opened = await harness.openPull("test/1-x", { a: "x" });
    const { number, id, head } = opened;
    const pull = product.pulls.get(number);
    const { actor, conclusion } = await refusals.publishSpoof(harness, pull);
    assert.deepEqual([actor, conclusion], [CI_ACTOR, "success"]);
    assert.notEqual(actor.app?.id, appActorOf("reviewer").app?.id);
    assert.equal(checkNamed(harness, head, REVIEW), undefined);
    const passed = { name: REVIEW, conclusion: "success" };
    for (const step of steps.split(" "))
      await (step === "arm"
        ? harness.changePull("enablePullRequestAutoMerge", id, head)
        : product.createCheck(head, passed, appActorOf("reviewer")));
    const judged = t.mock.fn();
    refusals.checkArmedOnce(harness, judged, ["phase", pull]);
    assert.equal(judged.mock.calls[0]?.arguments[1], expected, steps);
  }
});

test("a waived check leaves one approved head clean while the check is absent", async (t) => {
  const harness = await GithubHarness.start(t);
  const { product } = harness.github;
  const { number, head } = await harness.openPull("test/1-x", { a: "x" });
  const pull = product.pulls.get(number);

  const status = async () => (await product.pulls.mergeState(pull)).status;

  await refusals.publishSpoof(harness, pull);
  await harness.review(number, head, "APPROVE");
  product.checks.waive(harness.main, CI);
  assert.equal(await status(), "BLOCKED");
  product.checks.waive(head, CI);
  assert.equal(await status(), "CLEAN");
  assert.ok(!product.checks.all(head).some(({ name }) => name === CI));
  const failure = { name: CI, conclusion: "failure" };
  await product.createCheck(head, failure, CI_ACTOR);
  assert.equal(await status(), "BLOCKED");
});

test("a refusal or a partial failure counts only for its own exact reason", () => {
  const split = "a required split reviewer failed: security (backend_error): x";
  const gates =
    "planning error: required checks are not satisfied on head: Fixture CI";
  const refused = "disallowed_operation";
  const ready = "markPullRequestReadyForReview";

  const isMissing = (reason: string) =>
    refusals.refusesMissingCheck(reason, "head");

  const relay =
    (mode: "pr-only" | "foreign-branch", name = "gh") =>
    (reason: string) =>
      refusals.isRefused(mode, name, reason);

  const [inPrOnly, isForeign] = [relay("pr-only"), relay("foreign-branch")];
  const isUnready = relay("pr-only", ready);
  const { failedOneConcern } = refusals;
  for (const [judge, reason, expected] of [
    [failedOneConcern, split, true],
    [failedOneConcern, `${split}, compatibility (backend_error): x`, false],
    [failedOneConcern, split.replace("a required", "every"), false],
    [failedOneConcern, split.replace("security", "correctness"), false],
    [isMissing, `${gates} (Pending)`, true],
    [isMissing, `${gates} (Failed)`, false],
    [isMissing, `${gates} (Pending), Other (Failed)`, false],
    [isMissing, `${gates.replace("head", "other")} (Pending)`, false],
    [inPrOnly, `${refused} the relay is PR-only and x`, true],
    [inPrOnly, `${refused} gh flag is not allowlisted`, false],
    [inPrOnly, "upstream_error PR-only", false],
    [isUnready, `${refused} "${ready}" is not allowlisted`, true],
    [isUnready, `${refused} the relay is PR-only and x`, false],
    [isForeign, `${refused} does not belong to issue #2`, true],
    [isForeign, `${refused} the relay is PR-only`, false],
  ] as const)
    assert.equal(judge(reason), expected, reason);
});

const FAKE_SERVICES = String.raw`#!/bin/sh
echo "$(basename "$0") $1 $2" >> "$TMPDIR/calls"
case "$1" in
  push) echo '{"oid":"head"}' ;;
  review) echo '{"job_id":"job","loop_id":"loop"}' ;;
  relay-gh) echo 'https://github.com/fixture/pull/7' ;;
  wait)
    [ ! -e ../failed ] || exec echo '{"verdict":"approve"}'
    touch ../failed .foreman-e2e-release
    exit 2 ;;
esac
`;

test("a gated lane pushes a new head after its split review failed", (t) => {
  const root = temporaryDirectory(t);
  const cwd = join(root, "workspace");
  const mirror = bareRepository(root, "mirror", { f: "old\n" });
  execFileSync("git", ["clone", "--quiet", mirror, cwd]);
  const head = ["rev-parse", "HEAD"];
  const main = execFileSync("git", head, { cwd, encoding: "utf8" }).trim();
  for (const program of ["pair", "foreman"])
    writeFileSync(join(root, program), FAKE_SERVICES, { mode: 0o755 });
  writeFileSync(join(cwd, ".foreman-e2e-release"), "");
  const change = { issue: 28, branch: "b", file: "f", note: "n" };
  const mode = { after: "review", gate: "split-failure" } as const;
  const planned = { ...change, ...mode, supersedes: { pull: 1, main } };
  const [name = "", plan] = planEnvironment(planned).split(/=(.*)/s);
  const args = [join(DRIVERS, "scripted-lane.ts")];
  const { status, stderr } = spawnSync(process.execPath, args, {
    cwd,
    encoding: "utf8",
    timeout: 30_000,
    env: {
      PATH: `${root}:${process.env.PATH ?? ""}`,
      TMPDIR: root,
      FOREMAN_E2E_CAPABILITY_FILE: join(root, "capability"),
      FOREMAN_E2E_LANE: "implement",
      FOREMAN_E2E_MIRROR: mirror,
      FOREMAN_E2E_REPO: FIXTURE_REPO,
      FOREMAN_E2E_RUN_DIR: root,
      FOREMAN_RESULT: join(root, "result.json"),
      [name]: plan,
    },
  });
  assert.equal(status, 0, stderr);
  const calls = readFileSync(join(root, "calls"), "utf8");
  const rounds = calls.match(/^pair (?:push|review)/gm)?.join();
  assert.equal(rounds, "pair push,pair review,pair push,pair review");
});

test("temporary settings are restored, and an interruption stops their services", async (t) => {
  const { HOME } = process.env;
  const home = temporaryDirectory(t);
  process.env.HOME = home;

  t.after(() => {
    process.env.HOME = HOME;
  });

  const fake = new FakeServices();
  for (const name of ["foremand", "relayd"]) fake.loaded.add(labelOf(name));

  const execute: Executor = (program, args, options) => {
    assert.equal(options.uninterruptible, true);

    return fake.execute(program, args, options);
  };

  const restarts: string[] = [];

  const restart = async (name: string) => {
    await abortable(() => Promise.resolve());
    restarts.push(name);
  };

  const origin = "http://127.0.0.1:9/";
  const webhooks = new WebhookSender({ url: origin, secret: "synthetic" });
  const { withForemand, withPrOnly } = temporarySettings(
    { founder: "founder", uids: HOST_UIDS },
    { origin, webhooks },
    {
      installRelay: (host, overrides) => installRelay(host, overrides, execute),
      bootOut: (name, options) =>
        bootOut(name, { ...options, execute, clock: fake.clock }),
      restartRelay: () => restart("relayd"),
      restartForemand: () => restart("foremand"),
    },
  );

  const settings = () =>
    ["relayd.json", ".config/foreman/foremand.yaml"].map((path) => {
      const file = readFileSync(join(home, path), "utf8");
      const { pr_only, disable_auto_merge } = jsonRecord(JSON.parse(file));

      return pr_only ?? disable_auto_merge;
    });

  const restored = [undefined, undefined];
  assert.deepEqual(await withPrOnly(async () => settings()), [true, true]);
  assert.deepEqual(settings(), restored);
  const entered = ["relayd", "foremand"];
  assert.deepEqual(restarts.splice(0), [...entered, "foremand", "relayd"]);
  assert.equal(fake.loaded.size, 2);
  const interrupted = withPrOnly(async () => {
    interruptCommands();
    await restart("nothing");
  });
  await assert.rejects(interrupted, /interrupted.*;.*interrupted.*;/);
  assert.deepEqual([restarts, settings()], [entered, restored]);
  assert.equal(fake.loaded.size, 0);
  assert.equal(fake.commands.join().match(/\/install /g)?.length, 4);
  fake.loaded.add(labelOf("foremand"));
  const refused = withForemand({ disable_auto_merge: true }, async () => {});
  await assert.rejects(refused, /interrupted/);
  assert.deepEqual([settings(), fake.loaded.size], [restored, 0]);
});
