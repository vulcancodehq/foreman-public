import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import * as probes from "../scripts/macos-e2e/drivers/isolation-probes.ts";
import {
  CommandFailure,
  publicMessage,
} from "../scripts/macos-e2e/lib/failure.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { foremanJson } from "../scripts/macos-e2e/lib/foreman.ts";
import {
  run,
  type Execution,
  type Executor,
} from "../scripts/macos-e2e/lib/process.ts";
import {
  launchLane,
  readMarker,
  settledRevocation,
  takeCapability,
} from "../scripts/macos-e2e/lib/repository.ts";
import {
  withLane,
  type LaunchedLane,
} from "../scripts/macos-e2e/loopback/lane-steps.ts";
import { FakeForemand } from "./support/fake-foremand.ts";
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

test("a sandboxed command is named by the program that it wraps", async () => {
  const execute = () => Promise.resolve(commandExit(2, "ghp_out", "ghp_err"));

  const program = "/usr/local/bin/foreman";
  for (const [args, message] of [
    [["-p", "(version 1)", program, "launch"], "foreman ended with 2"],
    [["-D", "A=/b", "-f", "/x.sb", program], "foreman ended with 2"],
    [["-p", "(version 1)", "/tmp/ghp_a1B2"], "a command ended with 2"],
    [
      ["-D", "X=secret", "-f", "/secret", "--", program],
      "foreman ended with 2",
    ],
    [["--", "/usr/local/bin/pair"], "pair ended with 2"],
    [["-n", "profile", "/opt/node"], "node ended with 2"],
    [["-p", "x", "--", "/tmp/private-key"], "a command ended with 2"],
    [["/tmp/private-key", program], "a command ended with 2"],
    [["-p"], "a command ended with 2"],
  ] as const)
    await assert.rejects(run("/usr/bin/sandbox-exec", args, { execute }), {
      message,
    });
});

test("a failed foreman command names only a known error code", async () => {
  const secret = `ghp_${"a1B2".repeat(9)}`;

  const remote = (code: string, reason = secret) => ({
    error: `remote RPC error (${code}): ${reason}`,
  });

  const limit = "concurrency_limit";
  const pressure = "host pressure is critical: holding lane resumes";
  for (const [report, suffix] of [
    [{ error: secret, code: "not_found" }, " (not_found)"],
    [remote("internal_error"), " (internal_error)"],
    [remote(limit, pressure), " (pressure_critical)"],
    [{ error: pressure, code: limit }, " (pressure_critical)"],
    [remote(limit, `${pressure} ${secret}`), " (concurrency_limit)"],
    [
      remote(limit, "host pressure is ghp: holding lane resumes"),
      " (concurrency_limit)",
    ],
    [{ error: "unrelated", code: "pressure_warn" }, ""],
    [{ error: pressure, code: "pressure_critical" }, ""],
    [{ code: "pressure_warn" }, ""],
    [remote("pressure_critical", "unrelated"), ""],
    [remote("pressure_critical", pressure), ""],
    [{ ...remote(limit, pressure), code: "forbidden" }, ""],
    [{ ...remote("forbidden", pressure), code: limit }, ""],
    [{ ...remote(limit, pressure), code: null }, ""],
    [{ ...remote(limit, pressure), code: limit }, " (pressure_critical)"],
    [{ error: secret, code: secret }, ""],
    [remote(secret), ""],
    [{ error: `${secret} remote RPC error (forbidden): x` }, ""],
    [{ error: { code: "forbidden" } }, ""],
    [{}, ""],
    [secret, ""],
  ] as const) {
    const stdout = JSON.stringify(report);

    const execute = () => Promise.resolve(commandExit(2, stdout, secret));

    await assert.rejects(foremanJson(["launch"], { execute }), (error) => {
      assert.ok(error instanceof CommandFailure);
      assert.equal(error.message, `foreman ended with 2${suffix}`, stdout);
      assert.ok(!publicMessage(error).includes("ghp"), stdout);

      return true;
    });
  }
});

/** A `foremand` that answers its first launches with `refusals`. */
function pressedForemand(t: TestContext) {
  const foremand = new FakeForemand(t);
  const refusals: Execution[] = [];

  const execute: Executor = async (program, args, options) => {
    if (program === "/usr/bin/sudo") return commandExit(0);
    const refusal = args.includes("launch") ? refusals.shift() : undefined;

    return refusal ?? foremand.execute(program, args, options);
  };

  return {
    foremand,
    refusals,
    launch: (issue: number) =>
      launchLane({ artifacts: { headSha: "a".repeat(40) } }, issue, {
        account: "primary",
        script: "hold",
        execute,
        clock: foremand.clock,
      }),
  };
}

const refusal = (code: string, message: string) =>
  commandExit(
    2,
    JSON.stringify({
      error: `remote RPC error (${code}, retry_at=1300): ${message}`,
      exit: 2,
    }),
  );

const PAUSED = "pausing new lane launches";

test("a stock launch outlasts host pressure and no other refusal", async (t) => {
  const warn = refusal("concurrency_limit", `host pressure is warn: ${PAUSED}`);
  const critical = refusal(
    "concurrency_limit",
    `host pressure is critical: ${PAUSED}`,
  );
  const passing = pressedForemand(t);
  passing.refusals.push(critical, critical, warn);
  await passing.launch(21);
  assert.deepEqual([...passing.foremand.running], [21]);
  assert.equal(passing.foremand.clock.now(), 15_000);

  for (const [answer, reason] of [
    [refusal("forbidden", `host pressure is warn: ${PAUSED}`), " (forbidden)"],
    [
      refusal("concurrency_limit", "global max_lanes limit reached (2+1 > 2)"),
      " (concurrency_limit)",
    ],
    [refusal("ghp_code", "ghp_message"), ""],
    [refusal("pressure_critical", `host pressure is critical: ${PAUSED}`), ""],
    [commandExit(2, '{"code":"pressure_warn","error":"unrelated"}'), ""],
    [
      commandExit(
        2,
        JSON.stringify({
          code: "forbidden",
          error: `remote RPC error (concurrency_limit): host pressure is warn: ${PAUSED}`,
        }),
      ),
      "",
    ],
    [commandExit(2, "ghp_output", "ghp_error"), ""],
  ] as const) {
    const { foremand, refusals, launch } = pressedForemand(t);
    refusals.push(answer);
    await assert.rejects(launch(21), (error) => {
      assert.ok(error instanceof CommandFailure);
      assert.equal(error.message, `foreman ended with 2${reason}`);

      return true;
    });
    assert.equal(foremand.clock.now(), 0);
    assert.deepEqual([foremand.open, foremand.running.size], [[], 0]);
  }

  const stuck = pressedForemand(t);
  stuck.refusals.push(...Array.from({ length: 100 }, () => critical));
  await assert.rejects(stuck.launch(21), /host pressure to let lane #21 start/);
  assert.equal(stuck.foremand.clock.now(), 180_000);
});

test("a lane that fails before its marker names only a known stage", async () => {
  const token = `ghp_${"a1B2".repeat(9)}`;
  for (const [marker, expected] of [
    [
      { code: "capability", status: 2, error: token },
      "Lane #21 ended too early (capability:2)",
    ],
    [{ code: token, error: token }, "Lane #21 ended too early (unknown)"],
    [null, "Timed out waiting for lane #21 to write live"],
  ] as const) {
    const execute: Executor = (_program, args) =>
      Promise.resolve(
        marker && args.at(-1)?.endsWith("-error.json")
          ? commandExit(0, JSON.stringify(marker))
          : commandExit(1),
      );

    const lane = { issue: 21, user: "foreman-lane", workspace: "/synthetic" };
    const { clock } = new FakeServices();
    await assert.rejects(
      readMarker(lane, "live", { execute, clock }),
      (error) => publicMessage(error).startsWith(expected),
    );
  }
});
