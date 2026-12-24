import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import * as probes from "../scripts/macos-e2e/drivers/isolation-probes.ts";
import { CommandFailure } from "../scripts/macos-e2e/lib/failure.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import type { Execution, Executor } from "../scripts/macos-e2e/lib/process.ts";
import {
  settledRevocation,
  takeCapability,
} from "../scripts/macos-e2e/lib/repository.ts";
import {
  withLane,
  type LaunchedLane,
} from "../scripts/macos-e2e/loopback/lane-steps.ts";
import {
  CAPABILITY,
  FakeServices,
  POLLING_MS,
  commandExit,
  isPublicFailure,
  runProbe,
  temporaryDirectory,
} from "./support/macos-e2e.ts";

const refusals = (cases: probes.Cases) =>
  Object.fromEntries(
    Object.entries(cases).map(([name, [code]]) => [name, code]),
  );

test("a probe presents the capability from its stdin to the daemon of each case", async (t) => {
  const job = "synthetic-job";
  const [head, base] = ["a".repeat(40), "b".repeat(40)];
  const target = JSON.stringify({ repo: FIXTURE_REPO, pr: 7, head, base, job });
  for (const [mode, subject, cases] of [
    ["not-owned", target, probes.NOT_OWNED_CASES],
    ["owned", target, probes.OWNED_CASES],
    ["foreign", FIXTURE_REPO, probes.FOREIGN_CASES],
    ["lane", FIXTURE_REPO, probes.LANE_CASES.live],
  ] as const) {
    const { stdout, requests, report } = await runProbe(
      t,
      [mode, subject],
      ({ params }) => (params.capability === CAPABILITY ? "ok" : "missing"),
    );
    const names = Object.keys(cases);
    const accepted = Object.fromEntries(names.map((name) => [name, "ok"]));
    assert.deepEqual(report, accepted, mode);
    assert.equal(requests.length, names.length, mode);
    assert.ok(!stdout.includes(CAPABILITY), mode);
    for (const { socket, op, params } of requests) {
      const [service = ""] = op.split(".");
      if (["qa", "reviewer"].includes(service))
        assert.ok(socket.startsWith(`${service}/`), op);
      if (subject === target)
        assert.ok(params.pr === 7 || params.job_id === job, op);
    }
  }
});

test("the boundary probe sends no capability, then a forged one, and never a live one", async (t) => {
  const presented = new Set<unknown>();
  const { report } = await runProbe(
    t,
    ["boundaries", "{}", FIXTURE_REPO],
    ({ params }) => {
      if (Object.keys(params).length === 0) return "forbidden";
      presented.add(params.capability);

      return "unauthorized_capability";
    },
  );
  assert.partialDeepStrictEqual(report, refusals(probes.CAPABILITY_CASES));
  const [missing, forged, ...others] = presented;
  assert.deepEqual([missing, others], [undefined, []]);
  assert.match(JSON.stringify(forged), /^"v1\.[\w-]{20,}\.[\w-]{43}"$/);
  assert.notEqual(forged, CAPABILITY);
});

test("the revocation probe takes the capability from its stdin and leaves files alone", async (t) => {
  const file = join(temporaryDirectory(t), "capability");
  writeFileSync(file, "untouched");
  for (const [answer, lane, expected] of [
    ["capability_revoked", "forbidden: it was revoked", undefined],
    ["ok", "ok", "ok"],
    ["not_found", "forbidden: another reason", "forbidden"],
  ] as const) {
    const { stdout, requests, report } = await runProbe(
      t,
      ["revoked", FIXTURE_REPO, file],
      ({ socket }) => (socket.startsWith("lane/") ? lane : answer),
    );
    assert.deepEqual(
      report,
      expected === undefined
        ? refusals(probes.REVOKED_CASES)
        : {
            "revoked-relay": answer,
            "revoked-lane": expected,
            "revoked-reviewer": answer,
            "revoked-qa": answer,
          },
    );
    assert.equal(requests.length, 4);
    for (const { op, params } of requests)
      assert.equal(params.capability, CAPABILITY, op);
    assert.ok(!stdout.includes(CAPABILITY));
    assert.equal(readFileSync(file, "utf8"), "untouched");
  }
});

/** Polls a revocation whose probes print `outputs` in turn, and then the last one again. */
async function pollRevocation(outputs: readonly Execution[]) {
  const { clock } = new FakeServices();
  let attempts = 0;

  const execute: Executor = (_program, args, { input }) => {
    assert.equal(input, CAPABILITY);
    assert.ok(!args.join(" ").includes(CAPABILITY));
    const output = outputs[Math.min(attempts, outputs.length - 1)];
    attempts += 1;
    assert.ok(output);

    return Promise.resolve(output);
  };

  const options = { execute, clock };
  const report = await settledRevocation("routed", CAPABILITY, options);

  return { report, attempts, elapsedMs: clock.now() };
}

test("a revocation is polled until every socket refuses the capability", async () => {
  const revoked = refusals(probes.REVOKED_CASES);
  const partial = { ...revoked, "revoked-lane": "forbidden" };
  const live = { ...revoked, "revoked-qa": "ok", "revoked-relay": "ok" };

  const print = (report: object) => commandExit(0, JSON.stringify(report));

  const settled = await pollRevocation([live, partial, revoked].map(print));
  assert.deepEqual([settled.report, settled.attempts], [revoked, 3]);
  for (const last of [live, partial]) {
    const { report, elapsedMs } = await pollRevocation([print(last)]);
    assert.deepEqual([report, elapsedMs], [last, POLLING_MS]);
  }
  await assert.rejects(pollRevocation([commandExit(1)]), CommandFailure);
});

test("only a file that holds a capability proves that a lane recorded one, and none is left", async () => {
  const take = async (stdout: string) => {
    const programs: unknown[] = [];

    const execute: Executor = (_program, args) => {
      programs.push(args.find((arg) => /^\/bin\/\w+$/.test(arg)));

      return Promise.resolve(commandExit(0, stdout));
    };

    try {
      return await takeCapability("primary", { execute });
    } finally {
      assert.deepEqual(programs, ["/bin/cat", "/bin/rm"], stdout);
    }
  };

  assert.equal(await take(CAPABILITY), CAPABILITY);
  for (const other of ["", "undefined", `${CAPABILITY}\n`, "v1.short.short"])
    await assert.rejects(take(other), isPublicFailure, other);
});

const LANE: LaunchedLane = {
  issue: 21,
  account: "routed",
  attemptId: "attempt",
  workspace: "/synthetic",
  plan: { issue: 21, branch: "b", file: "f", note: "n", after: "idle" },
};

test("a loopback lane is stopped before its capability is removed, whatever fails", async () => {
  const failure = new Error("the scenario failed");
  for (const [state, refused, isPassing, expected] of [
    ["running", "", true, ["lanes", "stop", "discard routed"]],
    ["running", "", false, ["lanes", "stop", "discard routed"]],
    ["running", "stop", true, ["lanes", "stop", "discard routed"]],
    ["running", "lanes", false, ["lanes", "stop", "discard routed"]],
    ["running", "discard routed", false, ["lanes", "stop", "discard routed"]],
    ["merged", "", true, ["lanes", "discard routed"]],
  ] as const) {
    const calls: string[] = [];

    const call = (name: string): Promise<Record<string, unknown>> => {
      calls.push(name);

      return name === refused
        ? Promise.reject(new Error(name))
        : Promise.resolve({ lanes: [{ attempt_id: LANE.attemptId, state }] });
    };

    const stage = {
      foreman: ([name = ""]: readonly string[]) => call(name),
      discardCapability: (account: string) => call(`discard ${account}`),
    };
    const work = withLane(stage, LANE, () =>
      isPassing ? Promise.resolve("done") : Promise.reject(failure),
    );
    if (isPassing) assert.equal(await work, "done");
    else await assert.rejects(work, (error) => error === failure);
    assert.deepEqual(calls, expected, `${state} ${refused}`);
  }
});
