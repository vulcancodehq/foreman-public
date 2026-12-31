import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { test } from "node:test";
import examples from "../contract/examples/output-formats.json" with { type: "json" };
import { jsonRecord } from "../scripts/distribution/json.ts";
import { planEnvironment } from "../scripts/macos-e2e/drivers/implement-lane.ts";
import {
  foremanJson,
  privilegedForeman,
  waitForForemand,
} from "../scripts/macos-e2e/lib/foreman.ts";
import {
  COMMAND_SCHEMAS,
  SchemaGuard,
  SchemaViolation,
  commandKey,
} from "../scripts/macos-e2e/lib/schema-guard.ts";
import {
  planOf,
  resumeForCheck,
  wakeNotice,
  withLane,
  type LaunchedLane,
} from "../scripts/macos-e2e/loopback/lane-steps.ts";
import { createsSession } from "../scripts/macos-e2e/scenarios/negative-security-isolation.ts";
import { FakeServices, commandExit } from "./support/macos-e2e.ts";

const LANES = { repo: "acme/app", all: false, lanes: [] };
const LANE = {
  attempt_id: "a",
  repo: "acme/app",
  issue: 1,
  attempt_num: 1,
  state: "parked_armed",
  route: "claude",
  account: "primary",
  started_at: "2026-01-01T00:00:00Z",
};

const refusal = (subject: string, rule: string) => (error: unknown) =>
  error instanceof SchemaViolation &&
  error.message.startsWith(`foreman ${subject} at `) &&
  error.message.includes(rule) &&
  !error.message.includes("ghp_");

test("every mapped command has a schema in the contract that compiles", () => {
  const path = "../contract/schema/command-results.schema.json";
  const source = readFileSync(resolve(import.meta.dirname, path), "utf8");
  const { $defs } = jsonRecord(JSON.parse(source));
  const guard = new SchemaGuard();
  for (const [command, definition] of COMMAND_SCHEMAS) {
    assert.ok(definition in jsonRecord($defs), command);
    for (const output of [{}, [], null])
      assert.equal(guard.validator(definition)(output), false, command);
  }
  assert.throws(() => guard.validator("absent"), /defines no absent output/);
});

test("a malformed output names its command, its schema and the broken rule", () => {
  const guard = new SchemaGuard();
  const args = ["lanes", "acme/app"];
  guard.parse(args, JSON.stringify({ ...LANES, lanes: [LANE] }));
  const { repo, all } = LANES;
  for (const [output, rule] of [
    [{ ...LANES, all: "no" }, "/type"],
    [{ repo, all }, "/required"],
    [{ ...LANES, ghp_private: 1 }, "/additionalProperties"],
    [{ ...LANES, lanes: [{ ...LANE, account: "ghp_x" }] }, "/enum"],
  ] as const)
    assert.throws(
      () => guard.parse(args, JSON.stringify(output)),
      refusal("lanes breaks #/$defs/v2-lanes", rule),
    );
});

test("an authority decision is judged by the v2 schema", () => {
  const guard = new SchemaGuard();
  const args = ["authority", "check", "acme/app"];
  const allowed = {
    repo: "acme/app",
    action: "visual-qa-override",
    subject: 7,
    decision: "allow",
    grant_id: "role:acme/app",
    role: "autonomous",
    reasons: [],
    policy_revision: 3,
    decision_id: "decision-1",
  };
  assert.deepEqual(guard.parse(args, JSON.stringify(allowed)), allowed);
  const { decision_id: _, ...undecided } = allowed;
  for (const [output, rule] of [
    [undecided, "/required"],
    [{ ...allowed, grant: null }, "/additionalProperties"],
    [{ ...allowed, decision: "maybe" }, "/enum"],
  ] as const)
    assert.throws(
      () => guard.parse(args, JSON.stringify(output)),
      refusal("authority check breaks #/$defs/v2-authority-check", rule),
    );
});

test("authority show is judged by its v2 schema, with or without a repository", () => {
  const guard = new SchemaGuard();
  const args = ["authority", "show"];
  const shown = examples.commands["v2-authority-show"];
  const { repo: _, ...everywhere } = shown;
  for (const output of [shown, everywhere])
    assert.deepEqual(guard.parse(args, JSON.stringify(output)), output);
  const { revision: _revision, ...unversioned } = shown;
  const [role] = shown.roles;
  for (const [output, rule] of [
    [unversioned, "/required"],
    [{ ...shown, ghp_private: 1 }, "/additionalProperties"],
    [{ ...shown, repo: null }, "/type"],
    [{ ...shown, roles: [{ ...role, role: "owner" }] }, "/enum"],
    [{ ...shown, grants: [{}] }, "/required"],
  ] as const)
    assert.throws(
      () => guard.parse(args, JSON.stringify(output)),
      refusal("authority show breaks #/$defs/v2-authority-show", rule),
    );
});

test("status may report the settings of a restricted host", () => {
  const guard = new SchemaGuard();
  const status = {
    ...examples.commands["v2-status"],
    disable_auto_merge: true,
    relay_policy_error: null,
    disable_visual_qa: true,
    visual_qa_required_by: ["acme/app"],
  };
  for (const output of [status, { ...status, relay_policy_error: "down" }])
    assert.deepEqual(guard.parse(["status"], JSON.stringify(output)), output);
  for (const malformed of [
    { disable_auto_merge: "yes" },
    { relay_policy_error: false },
    { disable_visual_qa: null },
    { visual_qa_required_by: "acme/app" },
    { visual_qa_required_by: [1] },
  ])
    assert.throws(
      () =>
        guard.parse(["status"], JSON.stringify({ ...status, ...malformed })),
      refusal("status breaks #/$defs/v2-status", "/type"),
      JSON.stringify(malformed),
    );
});

test("a command is named by its subcommand, whatever flags surround it", () => {
  for (const [args, key] of [
    ["--json --socket /tmp/x status", "status"],
    ["--timeout-ms 5 roles show", "roles show"],
    ["roles --socket /tmp/x show", "roles show"],
    ["authority show --json", "authority show"],
    ["roles set implementer --model x", "roles set"],
    ["--version", "--version"],
  ] as const)
    assert.equal(commandKey(args.split(" ")), key, args);
});

test("commands without a schema are listed apart and never refused", () => {
  const guard = new SchemaGuard();
  const commands =
    "logs lane a,config --explain,activity,telemetry export,logs";
  for (const command of commands.split(","))
    guard.parse(command.split(" "), '{"anything":true}');
  guard.parse(["lanes"], JSON.stringify(LANES));
  const unmapped = [...guard.unmapped].join();
  assert.equal(unmapped, "logs,config,activity,telemetry export");
});

test("only the output of a command that succeeded is judged", async () => {
  const guard = new SchemaGuard();

  const options = (status: number) => ({
    allowFailure: true,
    execute: () => Promise.resolve(commandExit(status, '{"error":"x"}')),
  });

  for (const call of [foremanJson, privilegedForeman]) {
    await assert.rejects(call(["lanes"], options(0), guard), SchemaViolation);
    await call(["lanes"], options(2), guard);
    await call(["lanes"], options(0));
  }
});

test("a poll retries a failed command but ends at any malformed success", async () => {
  const guard = new SchemaGuard();

  const poll = (
    command: string,
    ...answers: ReturnType<typeof commandExit>[]
  ) => {
    const { clock } = new FakeServices();

    const execute = () => Promise.resolve(answers.shift() ?? commandExit(1));

    const foreman = (args: readonly string[]) =>
      foremanJson(args, { execute, allowFailure: true }, guard);

    return command === "plan"
      ? planOf({ foreman }, { milestone: "v1" }, 1)
      : waitForForemand(true, { execute, clock }, guard);
  };

  for (const [stdout, rule] of [
    ["[]", "/type"],
    ["null", "/type"],
    ['{"ghp_x":', "JSON syntax"],
    ["", "JSON syntax"],
  ] as const) {
    const output = commandExit(0, stdout);
    const plan = refusal("plan breaks #/$defs/plan", rule);
    await assert.rejects(poll("plan", output), plan, stdout);
    const status = refusal("status breaks #/$defs/v2-status", rule);
    await assert.rejects(poll("status", output), status, stdout);
  }
  assert.equal(await poll("plan", commandExit(1, "{")), null);
  const answers = [commandExit(1, "{"), commandExit(0, "[]")];
  await assert.rejects(poll("status", ...answers), SchemaViolation);
  assert.throws(() => guard.parse(["logs"], "{"), SyntaxError);
});

const PARKED: LaunchedLane = {
  issue: 5,
  account: "primary",
  attemptId: "attempt-5",
  workspace: "/synthetic/5",
  plan: { issue: 5, branch: "b", file: "f", note: "n", after: "review" },
};

test("a malformed lane list fails its step once the lane is cleaned up", async () => {
  const end = async (stdout: string, work: () => Promise<unknown>) => {
    const calls: unknown[] = [];

    const stage = {
      foreman: (args: readonly string[]) => {
        calls.push(args[0]);

        const execute = () => Promise.resolve(commandExit(0, stdout));

        return foremanJson(args, { execute }, new SchemaGuard());
      },
      discardCapability: () => {
        calls.push("discard");

        return stdout === "{}" ? Promise.reject(new Error("rm")) : work();
      },
    };

    const ended = await withLane(stage, PARKED, work).catch((e: unknown) => e);
    assert.deepEqual(calls, ["lanes", "stop", "discard"]);

    return ended;
  };

  const failure = new Error("work");

  const done = () => Promise.resolve("done");

  assert.ok((await end("{}", done)) instanceof SchemaViolation);
  assert.equal(await end("{}", () => Promise.reject(failure)), failure);
  assert.equal(await end(JSON.stringify(LANES), done), "done");
});

test("a failed check resumes the parked attempt with the head to repair", async () => {
  const calls: (readonly string[])[] = [];
  const repairs = { pull: 7, head: "a", base: "b", check: "Fixture CI" };
  const host = {
    mirror: "/synthetic/mirror",
    laneEnvironment: () => [],
    foreman: (args: readonly string[]) =>
      Promise.resolve({ count: calls.push(args) }),
  };
  await resumeForCheck(host, PARKED, repairs);
  const [command = []] = calls;
  const start = /^resume --attempt-id attempt-5 --reason check_failed /;
  assert.match(command.join(" "), start);
  assert.equal(calls.length, 1);
  assert.ok(command.includes(planEnvironment({ ...PARKED.plan, repairs })));
});

test("only an action-required notice for the attempt's own failed check is its wake", async () => {
  const wake = {
    notice_id: "wake-attempt-5-7-check_failed",
    kind: "action_required",
    pr: 7,
  };
  const polls = [
    [],
    [{ ...wake, kind: "info" }],
    [{ ...wake, pr: 8 }],
    [{ ...wake, notice_id: "wake-attempt-6-7-check_failed" }],
    [{ ...wake, notice_id: "wake-attempt-5-7-conflict" }],
    [wake],
  ];
  const { clock } = new FakeServices();
  const found = await wakeNotice(
    { foreman: () => Promise.resolve({ open_notices: polls.shift() ?? [] }) },
    { attemptId: PARKED.attemptId, pull: 7 },
    clock,
  );
  assert.deepEqual([found, polls.length], [wake, 0]);
});

test("only a launch agent that sets SessionCreate leaves the founder's session", () => {
  assert.ok(createsSession({ SessionCreate: true }));
  for (const agent of [{}, { SessionCreate: false }, { SessionCreate: "true" }])
    assert.ok(!createsSession(agent), JSON.stringify(agent));
});
