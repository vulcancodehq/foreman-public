import assert from "node:assert/strict";
import { existsSync, mkdirSync, symlinkSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { test } from "node:test";
import { fetchMain } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import type { RpcReply } from "../scripts/macos-e2e/drivers/unix-rpc.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import {
  CLASSIFICATION,
  GATE,
  checkNamed,
  classified,
  neverCovered,
  passedCheck,
  succeeded,
} from "../scripts/macos-e2e/loopback/check-evidence.ts";
import {
  MAINTAINER,
  appActorOf,
} from "../scripts/macos-e2e/loopback/identities.ts";
import { openedHead } from "../scripts/macos-e2e/loopback/pull-steps.ts";
import { cancelInFlight } from "../scripts/macos-e2e/loopback/slow-diagnostic.ts";
import {
  GithubHarness,
  REVIEW,
  bareRepository,
} from "./support/fake-github.ts";
import { temporaryDirectory } from "./support/macos-e2e.ts";

test("only a success of the check's own App is evidence that it passed", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  const reviewer = appActorOf("reviewer");

  const publish = (patch: object, actor = reviewer) =>
    product.createCheck(main, { name: REVIEW, ...patch }, actor);

  await publish({ conclusion: "success" }, appActorOf("lanes"));
  assert.equal(checkNamed({ github }, main, REVIEW), undefined);
  for (const conclusion of ["skipped", "neutral", "failure", "timed_out"]) {
    await publish({ conclusion });
    await assert.rejects(
      passedCheck({ github }, main, REVIEW),
      /did not succeed/,
      conclusion,
    );
  }
  const pending = await publish({ status: "in_progress" });
  assert.ok(!succeeded(pending));
  const { id } = pending;
  await product.updateCheck(id, { conclusion: "success" }, reviewer);
  assert.partialDeepStrictEqual(await passedCheck({ github }, main, REVIEW), {
    id,
    headSha: main,
    status: "completed",
    conclusion: "success",
  });
});

const classification = (payload: object) => ({
  output: {
    text: `Synthetic\n<!-- foreman-visual-attest:v1 -->\n${JSON.stringify(payload)}\n`,
  },
});

test("a UI or non-UI classification counts only as a success for its own head", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  const base = "b".repeat(40);
  for (const as of ["ui", "non-ui"] as const) {
    const payload = { classification: as, base_sha: base, head_sha: main };

    const publish = (conclusion: string, claimed: object = payload) =>
      product.createCheck(
        main,
        { name: CLASSIFICATION, conclusion, ...classification(claimed) },
        appActorOf("control"),
      );

    const judged = () =>
      classified({ github }, { headSha: main }, { base, as });

    for (const conclusion of ["skipped", "neutral", "failure"]) {
      await publish(conclusion);
      await assert.rejects(judged(), /proves nothing/, `${as} ${conclusion}`);
    }
    await publish("success", { ...payload, head_sha: "c".repeat(40) });
    await assert.rejects(judged(), /proves nothing/, `${as} of another head`);
    await publish("success");
    assert.deepEqual(await judged(), payload);
  }
});

test("a success or a delegation that was replaced still counts as coverage", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  const [control, qa] = [appActorOf("control"), appActorOf("qa")];

  const unknown = classification({ classification: "unknown" });
  const refused = { conclusion: "action_required" };
  for (const [name, actor, covered, replaced] of [
    [GATE, qa, { conclusion: "success" }, refused],
    [
      CLASSIFICATION,
      control,
      { ...refused, ...classification({ delegation: { grant: "role:x" } }) },
      { ...refused, ...unknown },
    ],
  ] as const) {
    const sha = await product.git.commitFiles(main, [], `Judge ${name}`);
    await product.createCheck(sha, { name, ...replaced }, actor);
    assert.ok(neverCovered(product.checks.history(sha)), name);
    const { id } = await product.createCheck(sha, { name, ...covered }, actor);
    await product.updateCheck(id, replaced, actor);
    assert.ok(neverCovered(product.checks.all(sha)), name);
    assert.ok(!neverCovered(product.checks.history(sha)), name);
  }
});

const PULL = { number: 7, headSha: "a".repeat(40) };

/** Answers the diagnostic socket from memory and records each operation. */
function diagnostics(answers: Record<string, () => Promise<RpcReply>>) {
  const operations: string[] = [];

  return {
    operations,
    groups: [] as number[],
    diagnose: (op: string) => {
      operations.push(op);

      return answers[op]?.() ?? Promise.reject(new Error(op));
    },
    processGroup(pid: number) {
      this.groups.push(pid);

      return Promise.resolve(pid);
    },
    isGone: () => true,
  };
}

const reply = (fields: Partial<RpcReply>): RpcReply => ({
  ok: true,
  code: "",
  message: "",
  result: null,
  ...fields,
});

test("a diagnostic is matched to its own start before it is cancelled", async () => {
  const own = {
    state: "started",
    repo: FIXTURE_REPO,
    pr: PULL.number,
    head_sha: PULL.headSha,
  };
  const ended = Promise.withResolvers<RpcReply>();
  const observed: object[] = [{ ...own, id: "earlier", pid: 10 }];
  const stage = diagnostics({
    "diag.pr_check": () => {
      observed.push(
        { ...own, id: "1", pid: 11, repo: "acme/other" },
        { ...own, id: "2", pid: 12, pr: 8 },
        { ...own, id: "3", pid: 13, head_sha: "b".repeat(40) },
        { ...own, id: "4", pid: 14, run_id: "foremand-pr-check-1" },
        { ...own, id: "5", pid: 15, state: "held" },
        { ...own, id: "6", pid: 16 },
      );

      return ended.promise;
    },
    "diag.watch_events": () => Promise.resolve(reply({ result: observed })),
    "diag.cancel": () => {
      ended.resolve(reply({ ok: false, code: "cancelled" }));

      return Promise.resolve(reply({}));
    },
  });
  const failed: string[] = [];
  await cancelInFlight(
    stage,
    (id, ok) => {
      if (!ok) failed.push(id);
    },
    PULL,
  );
  assert.deepEqual([failed, stage.groups], [[], [16]]);
  assert.equal(stage.operations.filter((op) => op === "diag.cancel").length, 1);
});

test("an interruption while a diagnostic starts escapes nowhere and still cancels it", async (t) => {
  const escaped = t.mock.fn();
  process.on("unhandledRejection", escaped);

  t.after(() => {
    process.off("unhandledRejection", escaped);
  });

  const observing = Promise.withResolvers<null>();
  const observation = Promise.withResolvers<RpcReply>();
  let isStarted = false;
  const stage = diagnostics({
    "diag.pr_check": () => {
      isStarted = true;

      return Promise.reject(new Error("interrupted"));
    },
    "diag.watch_events": () => {
      if (!isStarted) return Promise.resolve(reply({ result: [] }));
      observing.resolve(null);

      return observation.promise;
    },
    "diag.cancel": () => Promise.reject(new Error("interrupted")),
  });
  const work = cancelInFlight(stage, () => {}, PULL);
  await observing.promise;
  for (let turn = 0; turn < 3; turn += 1) await new Promise(setImmediate);
  observation.reject(new Error("interrupted"));
  await assert.rejects(work, /interrupted/);
  assert.equal(stage.operations.at(-1), "diag.cancel");
  assert.equal(escaped.mock.callCount(), 0);
});

test("a resumed lane rebuilds only on the commit that it conflicts with", (t) => {
  const root = temporaryDirectory(t);
  const mirror = bareRepository(root, "mirror", { "a.txt": "a\n" });
  const linked = join(root, "linked.git");
  symlinkSync(mirror, linked);
  const workspace = join(root, "workspace");
  mkdirSync(workspace);
  execFileSync("git", ["init", "--quiet"], { cwd: workspace });
  const main = execFileSync("git", ["--git-dir", mirror, "rev-parse", "main"], {
    encoding: "utf8",
  }).trim();
  const config = join(workspace, ".git/foreman-e2e-safe.gitconfig");

  assert.equal(fetchMain(workspace, linked, main), main);
  assert.ok(!existsSync(config));
  assert.throws(
    () => fetchMain(workspace, linked, "b".repeat(40)),
    /not the commit that conflicts/,
  );
  assert.throws(() => fetchMain(workspace, join(root, "absent"), main));
  assert.ok(!existsSync(config));
});

test("a later push does not change the head that a pull request opened with", async (t) => {
  const harness = await GithubHarness.start(t);
  const { head, number } = await harness.openPull("lane/first", {
    "a.txt": "first\n",
  });
  await harness.push("lane/first", head, { "a.txt": "second\n" });
  const pull = harness.github.product.pulls.get(number);
  assert.notEqual(pull.headSha, head);
  assert.equal(await openedHead(harness, pull), head);
});

test("a pull request that is visible but not yet announced has its opening head", async (t) => {
  const { github, main } = await GithubHarness.start(t);
  const { product } = github;
  await product.createBranch("lane/slow", main, MAINTAINER);
  const files = [{ path: "a.txt", contents: Buffer.from("slow\n") }];
  const change = { parent: main, files, message: "Change" };
  const head = await product.commit("lane/slow", change, MAINTAINER);

  const [visible, gate] = [
    Promise.withResolvers<null>(),
    Promise.withResolvers<null>(),
  ];
  const updateRef = product.git.updateRef.bind(product.git);
  t.mock.method(
    product.git,
    "updateRef",
    async (...args: Parameters<typeof updateRef>) => {
      visible.resolve(null);
      await gate.promise;

      return updateRef(...args);
    },
  );
  const draft = { title: "Slow", body: "", draft: false, base: "main" };
  const opening = github.exclusively(() =>
    product.pulls.create({ ...draft, head: "lane/slow" }, MAINTAINER),
  );
  await visible.promise;
  const [pull] = product.pulls.all();
  assert.ok(pull);
  assert.ok(!github.events.some(({ action }) => action === "opened"));
  const reading = openedHead({ github }, pull);
  gate.resolve(null);
  assert.equal(await reading, head);
  await opening;
});
