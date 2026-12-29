import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { planEnvironment } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import { scriptedReview } from "../scripts/macos-e2e/drivers/scripted-reviewer.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { planScenarios, suiteOf } from "../scripts/macos-e2e/lib/plan.ts";
import {
  openArtifacts,
  sealArtifacts,
} from "../scripts/macos-e2e/lib/prepared.ts";
import {
  DELEGATED_SCENARIO,
  countAssertions,
  emptyNestedResult,
} from "../scripts/macos-e2e/lib/summary.ts";
import { withHome } from "../scripts/macos-e2e/lib/provision.ts";
import { withProgram } from "../scripts/macos-e2e/loopback/host-stage.ts";
import { MAINTAINER } from "../scripts/macos-e2e/loopback/identities.ts";
import {
  installEnvironment,
  playwrightPaths,
} from "../scripts/macos-e2e/loopback/playwright.ts";
import { startFixtureGithub } from "../scripts/macos-e2e/loopback/fixture-github.ts";
import {
  rearmReviewed,
  reviewedWebhooks,
} from "../scripts/macos-e2e/loopback/pull-steps.ts";
import {
  WebhookSender,
  areDelivered,
  failedDeliveries,
  missingDeliveries,
  type Delivery,
} from "../scripts/macos-e2e/loopback/webhooks.ts";
import {
  GithubHarness,
  bareRepository,
  webhookReceiver,
} from "./support/fake-github.ts";
import { temporaryDirectory } from "./support/macos-e2e.ts";

test("webhooks are lost only while a scenario withholds them", async (t) => {
  const { github, received } = await GithubHarness.start(t);
  const { webhooks } = github;

  const file = (title: string) =>
    github.product.issues.create(
      { title, body: "", labels: [], milestone: null, type: null },
      MAINTAINER,
    ).number;

  const inFlight = file("In flight");
  const missed = await webhooks.withhold(() => {
    assert.equal(webhooks.deliveries.length, 1);

    return Promise.resolve(file("Missed"));
  });
  const delivered = file("Delivered");
  await webhooks.drain();
  assert.deepEqual(
    webhooks.deliveries.map(({ subject, outcome }) => [subject, outcome]),
    [
      [inFlight, 200],
      [missed, "withheld"],
      [delivered, 200],
    ],
  );
  assert.deepEqual(
    received.map(({ payload }) => jsonRecord(payload.issue).title),
    ["In flight", "Delivered"],
  );
  await assert.rejects(
    webhooks.withhold(() => Promise.reject(new Error("The scenario failed"))),
  );
  file("Delivered after a failure");
  await webhooks.drain();
  assert.equal(webhooks.deliveries.at(-1)?.outcome, 200);
  for (const url of [
    "https://127.0.0.1:1/x",
    "http://192.0.2.1:80/x",
    "http://localhost:80/x",
    "http://127.0.0.1.example.test:80/x",
  ])
    assert.throws(() => new WebhookSender({ url, secret: "s" }), url);
});

const delivery = (
  outcome: Delivery["outcome"],
  target: Partial<Delivery> = {},
): Delivery => ({
  id: String(outcome),
  event: "push",
  subject: "a".repeat(40),
  outcome,
  ...target,
});

test("webhooks cover a scenario only when some arrive and every loss is declared", () => {
  const paused = [delivery("paused"), delivery("paused")];
  const withheld = [delivery("withheld"), delivery("withheld")];
  const accepted = [delivery(200), delivery(204)];
  for (const [deliveries, covered] of [
    [[], false],
    [paused, false],
    [withheld, false],
    [[...accepted, ...paused], false],
    [[...accepted, delivery(302)], false],
    [[...accepted, delivery(500)], false],
    [[...accepted, delivery("unreachable")], false],
    [[...accepted, ...withheld], true],
  ] as const) {
    const outcomes = deliveries.map(({ outcome }) => outcome).join();
    assert.equal(areDelivered(deliveries), covered, outcomes);
  }
  assert.deepEqual(failedDeliveries([...accepted, ...paused]), paused);
});

test("a required webhook is missing whatever else foremand accepted", () => {
  const pull = { number: 7, headSha: "b".repeat(40) };
  const required = reviewedWebhooks(pull, ["Visual QA"]);
  const complete = required.map((target) => delivery(200, target));
  assert.deepEqual(missingDeliveries(complete, required), []);
  const unrelated = [
    { ...required[0], subject: 8 },
    { ...required[0], action: "edited" },
    { ...required[2], check: "Pair review" },
    { ...required[2], subject: "c".repeat(40) },
  ].map((target) => delivery(200, target));
  assert.ok(areDelivered(unrelated));
  assert.deepEqual(missingDeliveries(unrelated, required), required);
  for (const [index, target] of required.entries())
    for (const outcome of [500, "paused", "withheld"] as const) {
      const others = complete.toSpliced(index, 1, delivery(outcome, target));
      assert.deepEqual(
        missingDeliveries([...unrelated, ...others], required),
        [target],
        `${target.event} ${String(outcome)}`,
      );
    }
});

test("the fixture's first state exists before any webhook is sent", async (t) => {
  const root = temporaryDirectory(t);
  const { received, url } = await webhookReceiver(t);
  const [product, evidence] = ["product", "evidence"].map((name) =>
    bareRepository(root, name, { "a.txt": "a\n" }),
  );
  assert.ok(product && evidence);
  const github = await startFixtureGithub({
    product,
    evidence,
    webhook: { url, secret: "synthetic-webhook-secret" },
    port: 0,
  });

  t.after(() => github.close());

  await github.webhooks.drain();
  assert.equal(github.product.issues.all().length, 1);
  assert.deepEqual(received, []);
  assert.deepEqual(
    github.webhooks.deliveries.map(({ outcome }) => outcome),
    ["paused"],
  );
});

test("the scripted reviewer refuses only a marked first round and resolves its finding", () => {
  const marker = "FOREMAN_E2E_REVIEW=request-changes-once";

  const prompt = (round: number, text = "") =>
    `Review PR #7 in ${FIXTURE_REPO}, round ${String(round)}. ${text}`;

  const finding = `{"id": "F1", "status": "open", "title": "Complete the scripted follow-up"}`;

  assert.equal(scriptedReview(prompt(1), []).verdict, "approve");
  const refused = scriptedReview(prompt(1, marker), ["verification"]);
  assert.equal(refused.verdict, "request_changes");
  assert.deepEqual(refused.verification, []);
  const second = scriptedReview(prompt(2, `${marker} ${finding}`), []);
  assert.equal(second.verdict, "approve");
  assert.partialDeepStrictEqual(second.resolutions, [
    { finding: "F1", disposition: "resolved" },
  ]);
});

test("a suite selects its scenarios, and the plan decides what to prepare", () => {
  const [stock, loopback] = [planScenarios([]), planScenarios([], "loopback")];
  assert.ok(stock.every((id) => id.startsWith("stock-")));
  assert.deepEqual(loopback, [
    "loopback-lifecycle-and-arm",
    "loopback-races-conflicts-and-catchup",
    DELEGATED_SCENARIO,
  ]);
  assert.deepEqual(planScenarios([], "stock"), stock);
  assert.deepEqual(planScenarios([], "all"), [...stock, ...loopback]);
  const [first = ""] = stock;
  const [other = ""] = loopback;
  assert.deepEqual(planScenarios([other, first]), [first, other]);
  assert.deepEqual(planScenarios([other], "loopback"), [other]);
  assert.throws(() => planScenarios([first], "loopback"), /unknown scenario/);
  assert.throws(() => planScenarios([], "live"), /unknown suite/);
  assert.deepEqual(
    [stock, [other], [first, other]].map((plan) => suiteOf(plan)),
    ["stock", "loopback", "all"],
  );
});

test("a failed nested assertion is counted and keeps its result failed", async () => {
  const counted = emptyNestedResult();
  const failing = countAssertions(
    counted,
    (id, ok) => {
      if (!ok) throw new Error(id);
    },
    (check) => {
      check("holds", true);
      check("breaks", false);

      return Promise.resolve();
    },
  );
  await assert.rejects(failing, /breaks/);
  assert.deepEqual(counted, { ok: false, assertion_count: 2, failed_count: 1 });
});

test("the browser installs without any cache that the runner shares", () => {
  const plan = { root: "/work/artifacts/playwright", scratch: "/work/scratch" };
  const env = installEnvironment(
    {
      PATH: "/bin",
      HOME: "/Users/runner",
      GITHUB_TOKEN: "leaked",
      npm_config_cache: "/Users/runner/.npm",
      NPM_CONFIG_USERCONFIG: "/Users/runner/.npmrc",
      PLAYWRIGHT_BROWSERS_PATH: "/Users/runner/Library/Caches/ms-playwright",
      XDG_CACHE_HOME: "/Users/runner/.cache",
      RUNNER_TOOL_CACHE: "/Users/runner/hostedtoolcache",
    },
    plan,
  );
  assert.ok(!JSON.stringify(env).includes("/Users/runner"));
  assert.ok(!JSON.stringify(env).includes("leaked"));
  assert.equal(
    env.PLAYWRIGHT_BROWSERS_PATH,
    playwrightPaths(plan.root).browsers,
  );
  for (const shared of [
    { ...plan, root: "/Users/runner/.cache/playwright" },
    { ...plan, root: "/Users/runner/Library/Caches/ms-playwright" },
    { ...plan, root: "/Users/runner/hostedtoolcache/playwright" },
    { ...plan, scratch: "/Users/runner/.npm" },
    { ...plan, root: "relative/playwright" },
    { ...plan, scratch: `${plan.root}/scratch` },
  ])
    assert.throws(() => installEnvironment({}, shared), JSON.stringify(shared));
});

test("artifacts offer loopback fixtures only when the connected phase built them", (t) => {
  const versions = { previous: "0.1.0", current: "0.320.1" };
  const headSha = "a".repeat(40);

  const seal = (loopbackSha?: string) => {
    const root = join(temporaryDirectory(t), "artifacts");
    mkdirSync(join(root, "gh"), { recursive: true });
    writeFileSync(join(root, "gh/asset"), "asset");
    sealArtifacts(root, { versions, headSha, loopbackSha });

    return openArtifacts(root);
  };

  assert.equal(seal().loopback, undefined);
  assert.equal(seal("b".repeat(40)).loopback?.headSha, "b".repeat(40));
  assert.throws(() => seal("not-a-commit"));
});

test("the broker's launchd job changes its program and keeps every argument", () => {
  const plist = (...argv: string[]) =>
    `<array>${argv.map((value) => `<string>${value}</string>`).join("")}</array>`;

  const swap = { from: "/bin/brokerd", to: "/e2e/brokerd" };
  assert.equal(
    withProgram(plist(swap.from, "--run-as", "foreman-broker"), swap),
    plist(swap.to, "--run-as", "foreman-broker"),
  );
  for (const template of [plist("/other"), plist(swap.from, swap.from)])
    assert.throws(() => withProgram(template, swap), /no single program/);
});

test("the founder's launchd job gains HOME and keeps everything else", () => {
  const variables = (entries: string) =>
    `<key>EnvironmentVariables</key>\n    <dict>${entries}\n    </dict>`;

  const path = "\n        <key>PATH</key>\n        <string>/bin</string>";

  const plist = (environment: string) =>
    `<dict><array><string>/bin/foremand</string></array><key>ProcessType</key><string>Interactive</string>${environment}<key>Umask</key></dict>`;

  for (const [home, escaped] of [
    ["/Users/runner/e2e", "/Users/runner/e2e"],
    [
      `/a&b<c>"d"'e'/$&$1`,
      "/a&amp;b&lt;c&gt;&quot;d&quot;&apos;e&apos;/$&amp;$1",
    ],
  ] as const) {
    const entry = `\n        <key>HOME</key>\n        <string>${escaped}</string>`;
    for (const kept of [path, ""])
      assert.equal(
        withHome(plist(variables(kept)), home),
        plist(variables(entry + kept)),
      );
  }
  const complete = variables(path);
  for (const environment of [
    "",
    "<key>EnvironmentVariables</key>",
    "<key>EnvironmentVariables</key><string>x</string>",
    complete.replace("</dict>", ""),
    complete.replace("</string>", ""),
    complete.replace("PATH", "HOME"),
    complete + complete,
  ])
    assert.throws(
      () => withHome(plist(environment), "/home"),
      /no single environment/,
      environment,
    );
});

test("the founder confirms the rearm of a pull request that no lane is linked to", async () => {
  const commands: (readonly string[])[] = [];

  const foreman = (args: readonly string[]) => {
    commands.push(args);

    return Promise.resolve({});
  };

  await rearmReviewed({ foreman }, { number: 7 });
  assert.deepEqual(commands, [
    ["rearm", FIXTURE_REPO, "--pr", "7", "--confirm-unlinked"],
  ]);
});

const SCRIPTED_LANE = resolve(
  import.meta.dirname,
  "../scripts/macos-e2e/drivers/scripted-lane.ts",
);

const FAKE_SERVICES = String.raw`#!/bin/sh
state=open
[ ! -e "$FOREMAN_RESULT" ] || state=handed-back
printf '%s\0' "$state" "$(basename "$0")" "$@" >> "$FAKE_CALLS"
printf '\036' >> "$FAKE_CALLS"
case "$1" in
  push) echo '{"oid":"head"}' ;;
  review) echo '{"job_id":"job","loop_id":"loop"}' ;;
  wait) echo '{"verdict":"request_changes"}' ;;
  relay-gh) echo 'https://github.com/fixture/pull/7' ;;
esac
`;

test("a lane has its pull request refused once before it hands back, and never arms it", (t) => {
  const root = temporaryDirectory(t);
  const workspace = join(root, "workspace");
  const result = join(root, "result.json");
  const calls = join(root, "calls");
  const mirror = bareRepository(root, "mirror", { f: "old\n" });
  execFileSync("git", ["clone", "--quiet", mirror, workspace]);
  for (const program of ["pair", "foreman"])
    writeFileSync(join(root, program), FAKE_SERVICES, { mode: 0o755 });
  writeFileSync(join(workspace, ".foreman-e2e-release"), "");
  const [name = "", plan] = planEnvironment({
    issue: 28,
    branch: "b",
    file: "f",
    note: "n",
    after: "hand-back",
  }).split(/=(.*)/s);
  const { status, stderr } = spawnSync(process.execPath, [SCRIPTED_LANE], {
    cwd: workspace,
    encoding: "utf8",
    env: {
      PATH: `${root}:${process.env.PATH ?? ""}`,
      TMPDIR: tmpdir(),
      FAKE_CALLS: calls,
      FOREMAN_E2E_CAPABILITY_FILE: join(root, "capability"),
      FOREMAN_E2E_LANE: "implement",
      FOREMAN_E2E_REPO: FIXTURE_REPO,
      FOREMAN_E2E_RUN_DIR: root,
      FOREMAN_RESULT: result,
      [name]: plan,
    },
  });
  assert.equal(status, 0, stderr);
  const called = readFileSync(calls, "utf8")
    .split("\u001e")
    .slice(0, -1)
    .map((call) => call.split("\0"));
  assert.deepEqual(
    called.map(([state, program, ...args]) =>
      [state, program, ...args.slice(0, program === "pair" ? 1 : 3)].join(" "),
    ),
    [
      "open pair push",
      "open foreman relay-gh pr create",
      "open pair review",
      "open pair wait",
    ],
  );
  const body = called[1]?.find((arg) => arg.startsWith("--body=")) ?? "";
  assert.equal(
    scriptedReview(`Review PR #7 in fixture round 1\n${body}`, []).verdict,
    "request_changes",
  );
  const { outcome, pr } = jsonRecord(JSON.parse(readFileSync(result, "utf8")));
  assert.deepEqual({ outcome, pr }, { outcome: "hand_back", pr: 7 });
});
