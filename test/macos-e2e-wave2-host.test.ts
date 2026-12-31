import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { ignoreMarkers } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import {
  installRoles,
  removeProviders,
  withRestored,
} from "../scripts/macos-e2e/lib/configure.ts";
import { PublicFailure } from "../scripts/macos-e2e/lib/failure.ts";
import {
  acceptsNoVisualQa,
  checkDoctor,
  waitForPing,
} from "../scripts/macos-e2e/lib/inspect.ts";
import {
  hasAbandonedCommands,
  interruptCommands,
  run,
  type Execution,
  type Executor,
} from "../scripts/macos-e2e/lib/process.ts";
import {
  CREDENTIAL_CASES,
  judgesCredential,
  listsProviderRoute,
} from "../scripts/macos-e2e/lib/routes.ts";
import { SchemaViolation } from "../scripts/macos-e2e/lib/schema-guard.ts";
import {
  launchRefusal,
  resumeContextMode,
} from "../scripts/macos-e2e/scenarios/loopback-host-config.ts";
import {
  FakeServices,
  commandExit,
  temporaryDirectory,
} from "./support/macos-e2e.ts";

const ISSUE = { number: 28, milestone: "v1", base: "a".repeat(40), file: "f" };
const SECRET = "synthetic-provider";

test("each credential file must end in its own refusal, which shows no secret", () => {
  const started = { code: 0, stdout: `${SECRET}\n`, stderr: "" };
  for (const entry of CREDENTIAL_CASES) {
    const { name, refusal } = entry;
    const refused = { code: 2, stdout: "", stderr: `foremand: ${refusal}` };
    const [right, wrong] =
      refusal === undefined ? [started, refused] : [refused, started];
    assert.ok(judgesCredential(entry, right), name);
    for (const broken of [
      wrong,
      { ...right, code: 2 - right.code },
      { ...right, stdout: "", stderr: "foremand: other" },
      { ...refused, stderr: `${refused.stderr} ${SECRET}` },
    ])
      assert.ok(!judgesCredential(entry, broken), name);
  }
});

test("a provider route is listed only under its own name", () => {
  for (const [report, expected] of [
    [{ implementer_providers: { "e2e-provider-route": {} } }, true],
    [{ implementer_providers: { other: {} } }, false],
    [{}, false],
  ] as const)
    assert.equal(listsProviderRoute(report), expected);
});

test("a refused launch is judged without host pressure and starts no lane", async () => {
  const exhausted = "remote RPC error (concurrency_limit): all exhausted";
  for (const [last, expected] of [
    [{ error: exhausted }, exhausted],
    [{ launched: [] }, "launched"],
  ] as const) {
    const { clock } = new FakeServices();
    const answers = [{ error: "host pressure is warn: pausing" }, last];
    const stage = {
      foreman: (args: readonly string[]) => {
        assert.equal(args.slice(3).join(" "), "--route primary --dry-run");

        return Promise.resolve(answers.shift() ?? {});
      },
    };
    const route = { route: "primary", clock };
    assert.equal(await launchRefusal(stage, ISSUE, route), expected);
    assert.equal(answers.length, 0);
  }
});

test("the context mode comes from the log line of the lane's own attempt", async () => {
  const line = (attempt: string, mode: string) =>
    `INFO resuming lane attempt_id=${attempt} resume_context_mode="${mode}"`;

  const { clock } = new FakeServices();
  const other = line("attempt-6", "fresh_clean_checkpoint");
  const polls = [
    [other, "INFO parked attempt_id=attempt-5"],
    [other, line("attempt-5", "reused_thread")],
  ];
  const stage = {
    foreman: () => Promise.resolve({ lines: polls.shift() ?? [] }),
  };
  const mode = resumeContextMode(stage, { attemptId: "attempt-5" }, clock);
  assert.equal(await mode, "reused_thread");
});

test("the suite's own files leave a lane's worktree clean, and other files do not", (t) => {
  const cwd = temporaryDirectory(t);

  const git = (...args: string[]) =>
    execFileSync("git", args, { cwd, encoding: "utf8" }).trim();

  git("init", "--quiet", "--template=");
  writeFileSync(join(cwd, ".foreman-e2e-session.json"), "{}");

  const status = () => git("status", "--porcelain", "--untracked-files=normal");

  assert.notEqual(status(), "");
  ignoreMarkers(git("rev-parse", "--absolute-git-dir"));
  assert.equal(status(), "");
  writeFileSync(join(cwd, "unfinished.txt"), "");
  assert.equal(status(), "?? unfinished.txt");
});

const BACKEND_ONLY =
  "github_sync=pass spotlight_indexing=pass lane_pair=pass lane_gh_wrapper=pass lane_root_access=pass macos_seatbelt=pass visual_qa=pass sidecar_qa_lane=skip sidecar_qa_founder=skip";

test("one passing strict report must show that Visual QA is off", async () => {
  for (const [from, to, run] of [
    ["", "", {}],
    ["", "", { code: 1 }],
    ["", "", { ok: false }],
    ["", "", { strict: false }],
    ["github_sync=pass", "github_sync=fail", { code: 1, ok: false }],
    ["visual_qa=pass", "other=pass", {}],
    ["visual_qa=pass", "visual_qa=fail", {}],
    ["qa_lane=skip", "qa_lane=pass", {}],
    ["qa_founder=skip", "other=skip", {}],
    ["qa_founder=skip", "qa_lane=skip", {}],
    ["qa_lane=skip", "qa_founder=skip", {}],
  ] as const) {
    const { code, ...flags } = { code: 0, ok: true, strict: true, ...run };
    const checks = BACKEND_ONLY.replace(from, to)
      .split(" ")
      .map((entry) => entry.split("="))
      .map(([name, status]) => ({ name, status }));
    const services = new FakeServices();
    const output = commandExit(code, JSON.stringify({ ...flags, checks }));
    services.answers.set("doctor", output);
    const report = await checkDoctor(() => {}, "phase", services);
    const isValid = from === "" && Object.keys(run).length === 0;
    assert.equal(acceptsNoVisualQa(report), isValid, `${to} ${String(code)}`);
    if (isValid) assert.equal(services.commands.length, 1);
  }
});

test("a ping is repeated until foremand answers, but not after a schema violation", async () => {
  const { clock } = new FakeServices();

  const wait = (answers: (Execution | Error)[]) =>
    waitForPing(() => {
      const answer = answers.shift();

      return answer instanceof Error || !answer
        ? Promise.reject(answer ?? new Error("exhausted"))
        : Promise.resolve(answer);
    }, clock);

  const refused = commandExit(2, '{"error":"no socket"}');
  const pong = commandExit(0, '{"version":"1.2.3"}');
  const answers = [refused, commandExit(0, "{"), commandExit(0, "{}"), pong];
  assert.deepEqual(await wait(answers), { version: "1.2.3" });
  assert.equal(answers.length, 0);
  const violation = new SchemaViolation("ping");
  await assert.rejects(wait([refused, violation, pong]), violation);
});

test("each file is restored after an interruption, and every failure is named", async (t) => {
  const { HOME } = process.env;
  process.env.HOME = temporaryDirectory(t);

  t.after(() => {
    process.env.HOME = HOME;
  });

  const wait = ["-e", "setTimeout(String, 300)"];
  const abandoned = assert.rejects(run(process.execPath, wait), /interrupted/);
  interruptCommands();
  await abandoned;
  await assert.rejects(run(process.execPath, ["-e", ""]), /interrupted/);
  for (const [failsWork, failsRoles, expected] of [
    [false, false, /^done$/],
    [true, false, /^Error: work$/],
    [false, true, /^Error: install ended with 1$/],
    [true, true, /^Error: work.*; install ended with 1/],
  ] as const) {
    const restored: unknown[] = [];

    const execute: Executor = (_, args, { uninterruptible }) => {
      assert.ok(!hasAbandonedCommands());
      restored.push([args.at(-1), uninterruptible]);
      const fails = failsRoles && args.includes("/usr/bin/install");

      return Promise.resolve(commandExit(fails ? 1 : 0));
    };

    const work = () =>
      failsWork
        ? Promise.reject(new PublicFailure("work"))
        : Promise.resolve("done");

    const restores = [installRoles, removeProviders].map(
      (restore) => () => restore(execute),
    );
    assert.match(await withRestored(work, restores).catch(String), expected);
    assert.deepEqual(restored, [
      ["/private/etc/foreman/roles.json", true],
      ["/private/etc/foreman/providers.json", true],
    ]);
  }
});
