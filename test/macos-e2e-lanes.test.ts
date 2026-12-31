import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { CommandFailure } from "../scripts/macos-e2e/lib/failure.ts";
import { checkDoctor } from "../scripts/macos-e2e/lib/inspect.ts";
import {
  interruptCommands,
  type Clock,
  type CommandOptions,
  type Execution,
  type Executor,
} from "../scripts/macos-e2e/lib/process.ts";
import {
  capabilityFile,
  launchLane,
  stopLane,
  withLane,
} from "../scripts/macos-e2e/lib/repository.ts";
import { recordScenario } from "../scripts/macos-e2e/lib/summary.ts";
import { FakeForemand } from "./support/fake-foremand.ts";
import {
  FakeServices,
  POLLING_MS,
  commandExit,
  isPublicFailure,
} from "./support/macos-e2e.ts";

const REQUIRED = [
  "github_sync",
  "spotlight_indexing",
  "lane_pair",
  "lane_gh_wrapper",
  "lane_root_access",
  "macos_seatbelt",
];

/** One `foreman doctor --strict` run in which every required check passes, except as given. An `unknown` one is not reported. */
function doctorRun(
  statuses: Record<string, string> = {},
  report: Record<string, unknown> = {},
): Execution {
  const checks = Object.entries({
    ...Object.fromEntries(REQUIRED.map((name) => [name, "pass"])),
    ...statuses,
  })
    .filter(([, status]) => status !== "unknown")
    .map(([name, status]) => ({ name, status, detail: "private /path 7.0" }));
  const ok = checks.every(({ status }) => ["pass", "skip"].includes(status));
  const output = { ok, strict: true, checks, ...report };

  return commandExit(output.ok ? 0 : 1, JSON.stringify(output));
}

/** A command that needs `takesMs`, and that its caller stops at a shorter timeout. */
type TimedRun = Execution & { takesMs?: number };

const HANGS: TimedRun = { ...commandExit(0), takesMs: Infinity };

async function runFor(
  { takesMs = 0, ...run }: TimedRun,
  { timeoutMs = 30_000 }: CommandOptions,
  clock: Clock,
): Promise<Execution> {
  await clock.pause(Math.min(takesMs, timeoutMs));

  return takesMs > timeoutMs ? { ...run, status: "timeout" } : run;
}

const PURGED = commandExit(0);

/** Answers each poll with the next run, then repeats the last one. */
async function pollDoctor(
  runs: readonly TimedRun[],
  purged: Execution = PURGED,
) {
  const { clock } = new FakeServices();
  const messages: string[] = [];
  const startedAt: number[] = [];
  const purgedAt: number[] = [];

  const execute: Executor = (program, args, options) => {
    if (args.includes("/usr/sbin/purge")) {
      assert.deepEqual(
        [program, ...args],
        ["/usr/bin/sudo", "-n", "/usr/sbin/purge"],
      );
      purgedAt.push(clock.now());

      return Promise.resolve(purged);
    }
    const run = runs[Math.min(startedAt.length, runs.length - 1)];
    assert.ok(run);
    startedAt.push(clock.now());

    return runFor(run, options, clock);
  };

  const { status, assertions } = await recordScenario(
    "synthetic",
    (check) => checkDoctor(check, "phase", { execute, clock }).then(() => {}),
    (message) => messages.push(message),
  );

  return {
    status,
    assertions,
    startedAt,
    purgedAt,
    message: messages.join(""),
    elapsedMs: clock.now(),
  };
}

const STRICT = "phase: foreman doctor --strict passes";
const EVERY = "phase: the doctor ran every macOS check";

test("the doctor poll outlasts a transient failure of any kind", async () => {
  for (const [name, transient] of Object.entries({
    hang: HANGS,
    "malformed JSON": commandExit(1, "not json"),
    "no checks": commandExit(2, "{}"),
    finding: doctorRun({ host_pressure_and_governor: "warn" }),
    "skipped required check": doctorRun({ spotlight_indexing: "skip" }),
  })) {
    const { elapsedMs, startedAt, ...result } = await pollDoctor([
      transient,
      transient,
      doctorRun(),
    ]);
    assert.ok(elapsedMs < POLLING_MS, name);
    assert.equal(startedAt.length, 3, name);
    assert.deepEqual(
      result,
      {
        status: "passed",
        message: "",
        assertions: [
          { id: STRICT, ok: true },
          { id: EVERY, ok: true },
        ],
        purgedAt: [],
      },
      name,
    );
  }
});

test("a slow doctor passes on its first attempt", async () => {
  const slow = { ...doctorRun(), takesMs: 14_000 };
  const { status, startedAt } = await pollDoctor([slow]);
  assert.deepEqual([status, startedAt], ["passed", [0]]);
});

test("an attempt without a report hides no earlier finding, however late it starts", async () => {
  const finding: TimedRun = doctorRun({ lane_caches: "warn" });

  const findings = (count: number) =>
    Array.from({ length: count }, () => finding);

  for (const last of [HANGS, commandExit(1, "not json")])
    for (const [leftMs, early] of [
      [15_000, findings(120)],
      [12_500, findings(130)],
      [0.5, [...findings(178), { ...finding, takesMs: 249.5 }]],
    ] as const) {
      const { message, startedAt, elapsedMs } = await pollDoctor([
        ...early,
        last,
      ]);
      const name = `${last.stdout} ${String(leftMs)}`;
      assert.equal(startedAt[early.length], POLLING_MS - leftMs, name);
      assert.ok(message.includes("(lane_caches=warn)"), name);
      assert.equal(elapsedMs, POLLING_MS, name);
    }
});

test("a doctor that never passes fails with public names and statuses only", async () => {
  for (const [run, suffix] of [
    [doctorRun({ ghp_name: "ghp_status" }), " (unknown=unknown)"],
    [commandExit(1, "ghp_output"), " (doctor-command-failed)"],
    [HANGS, " (doctor-command-failed)"],
    [doctorRun({}, { strict: false }), ""],
    [{ ...doctorRun(), status: 1 }, ""],
  ] as const) {
    const { status, assertions, startedAt, purgedAt, message, elapsedMs } =
      await pollDoctor([run]);
    assert.deepEqual([status, purgedAt], ["failed", []]);
    assert.equal(elapsedMs, POLLING_MS);
    assert.deepEqual(assertions.at(-1), { id: STRICT, ok: false });
    assert.ok(startedAt.length > 1);
    assert.ok(
      message.startsWith(`synthetic failed: ${STRICT}${suffix}`),
      message,
    );
    assert.doesNotMatch(message, /ghp|private|7\.0/);
  }
});

/** The run whose failure `checkDoctor` describes as `reason`. */
const runOf = (reason: string) =>
  doctorRun(
    Object.fromEntries(new URLSearchParams(reason.replaceAll(", ", "&"))),
  );

const PRESSURE = "host_pressure_and_governor=fail";
const STARVED = `${PRESSURE}, spotlight_indexing=skip`;

test("the doctor waits longer, and purges once, only while host pressure is all that fails", async () => {
  for (const [first, during, purged] of [
    [PRESSURE, PRESSURE, PURGED],
    [PRESSURE, STARVED, commandExit(1)],
    [STARVED, STARVED, { ...PURGED, status: "timeout" }],
  ] as const) {
    const early = Array.from({ length: 181 }, () => runOf(first));
    const runs = [...early, runOf(during), runOf(first), doctorRun()];
    const polled = await pollDoctor(runs, purged);
    assert.equal(polled.status, "passed");
    assert.deepEqual(polled.purgedAt, [POLLING_MS]);
    assert.equal(polled.elapsedMs, POLLING_MS + 15_000);
    const stuck = await pollDoctor([runOf(during)]);
    assert.equal(stuck.elapsedMs, 225_000);
    assert.deepEqual(stuck.purgedAt, [POLLING_MS]);
    assert.ok(stuck.message.includes(`${STRICT} (${during})`), stuck.message);
  }
});

test("the longer doctor wait never starts, or ends, at a report of any other failure", async () => {
  const early = Array.from({ length: 180 }, () => runOf(PRESSURE));
  for (const [id, reason] of [
    [STRICT, "macos_seatbelt=fail"],
    [STRICT, `lane_pair=fail, ${PRESSURE}`],
    [STRICT, `${PRESSURE}, lane_pair=skip`],
    [STRICT, `spotlight_indexing=fail, ${PRESSURE}`],
    [STRICT, `${PRESSURE}, spotlight_indexing=unknown`],
    [EVERY, "spotlight_indexing=skip"],
    [EVERY, REQUIRED.map((name) => `${name}=unknown`).join(", ")],
  ] as const) {
    const runs = [...early, HANGS, runOf(PRESSURE), runOf(reason)];
    const polled = await pollDoctor([...runs, doctorRun()]);
    assert.deepEqual(polled.purgedAt, [POLLING_MS]);
    assert.equal(polled.startedAt.length, runs.length, reason);
    const stuck = await pollDoctor([runOf(reason)]);
    assert.deepEqual([stuck.elapsedMs, stuck.purgedAt], [POLLING_MS, []]);
    for (const { status, message } of [polled, stuck]) {
      assert.equal(status, "failed", reason);
      assert.ok(message.includes(`${id} (${reason})`), message);
      assert.doesNotMatch(message, /private|7\.0/);
    }
  }
});

const HOST = { artifacts: { headSha: "a".repeat(40) } };

function stockLanes(t: TestContext) {
  const foremand = new FakeForemand(t);
  /** The capability files that exist, and the lanes that ran when one was removed. */
  const [files, runningAtRemoval] = [new Set<string>(), new Set<number>()];

  const execute: Executor = async (program, args, options) => {
    if (program !== "/usr/bin/sudo") {
      const launched = await foremand.execute(program, args, options);
      if (args.includes("launch")) files.add(capabilityFile("primary"));

      return launched;
    }
    assert.deepEqual(args.slice(-4, -1), ["/bin/rm", "-f", "--"]);
    assert.equal(options.uninterruptible, true);
    files.delete(args.at(-1) ?? "");
    for (const issue of foremand.running) runningAtRemoval.add(issue);

    return commandExit(0);
  };

  const options = { execute, clock: foremand.clock };

  return {
    foremand,
    files,
    runningAtRemoval,
    launch: (issue: number) =>
      launchLane(HOST, issue, {
        account: "primary",
        script: "hold",
        ...options,
      }),
    during: <T>(issue: number, work: () => Promise<T>) =>
      withLane({ issue, account: "primary" }, work, options),
    stop: (issue: number) => stopLane({ issue }, options),
  };
}

test("a lane's issue closes in a later second than it opened, however fast the lane ends", async (t) => {
  const { foremand, launch, during, stop } = stockLanes(t);
  const second = Date.parse("2026-01-01T00:00:00Z");
  t.mock.timers.enable({ apis: ["Date"], now: second });
  for (const [issue, millisecond] of [
    [1, 0],
    [2, 999],
  ] as const) {
    t.mock.timers.setTime(second + millisecond);
    foremand.events.length = 0;
    await launch(issue);
    await during(issue, () => stop(issue));
    const [opened, closed, ...others] = foremand.events;
    assert.deepEqual([opened?.action, closed?.action], ["opened", "closed"]);
    assert.deepEqual(others, []);
    assert.equal(opened?.issue.updated_at, "2026-01-01T00:00:00Z");
    assert.deepEqual(closed?.issue, {
      number: issue,
      state: "closed",
      updated_at: "2026-01-01T00:00:01Z",
    });
  }
});

test("the stock lanes fit two admission slots because each one closes its issue", async (t) => {
  const { foremand, launch, during, stop } = stockLanes(t);
  for (const issue of [11, 12, 21]) {
    await launch(issue);
    await during(issue, () => stop(issue));
  }
  await launch(22);
  await during(22, async () => {
    await launch(23);
    await during(23, () => {
      assert.deepEqual([...foremand.running], [22, 23]);

      return stop(23);
    });
    await stop(22);
  });
  assert.deepEqual([foremand.open, foremand.running.size], [[], 0]);
});

test("two issues that stay open after their lanes starve a third", async (t) => {
  const { foremand, launch, stop } = stockLanes(t);
  for (const issue of [11, 12]) {
    await launch(issue);
    await stop(issue);
  }
  const before = foremand.clock.now();
  await assert.rejects(launch(21), isPublicFailure);
  assert.ok(foremand.clock.now() - before >= POLLING_MS);
  assert.deepEqual([foremand.open, foremand.running.size], [[11, 12], 0]);
});

test("a failed lane is stopped and its issue closed, whatever else fails", async (t) => {
  const failure = new Error("the scenario failed");
  for (const [refused, open, running] of [
    [[], [], []],
    [["stop"], [], [21]],
    [["closed"], [21], []],
    [["stop", "closed"], [21], [21]],
  ] as const) {
    const { foremand, launch, during } = stockLanes(t);
    await launch(21);
    for (const name of refused) foremand.refused.add(name);
    await assert.rejects(
      during(21, () => Promise.reject(failure)),
      (error) => error === failure,
      refused.join(),
    );
    assert.deepEqual(
      [foremand.open, [...foremand.running]],
      [open, running],
      refused.join(),
    );
  }
});

test("an issue whose lane does not launch is closed", async (t) => {
  const { foremand, launch } = stockLanes(t);
  foremand.refused.add("launch");
  await assert.rejects(
    launch(21),
    (error) => error instanceof CommandFailure && error.status === 1,
  );
  assert.deepEqual([foremand.open, foremand.running.size], [[], 0]);
});

test("a finished lane fails its scenario if its issue stays open", async (t) => {
  for (const [behaviour, polls] of [
    ["refused", false],
    ["ignored", true],
  ] as const) {
    const { foremand, launch, during, stop } = stockLanes(t);
    await launch(21);
    foremand[behaviour].add("closed");
    const before = foremand.clock.now();
    await assert.rejects(
      during(21, () => stop(21)),
      isPublicFailure,
      behaviour,
    );
    const elapsed = foremand.clock.now() - before;
    assert.ok(polls ? elapsed >= POLLING_MS : elapsed === 0, behaviour);
    assert.deepEqual(
      [foremand.open, foremand.running.size],
      [[21], 0],
      behaviour,
    );
  }
});

test("no file keeps the capability of a lane that passed, failed or never started", async (t) => {
  const { files, foremand, launch, during, stop, ...lanes } = stockLanes(t);
  await launch(11);
  assert.equal(files.size, 1);
  await during(11, () => stop(11));
  assert.equal(files.size, 0);
  await launch(12);
  await assert.rejects(during(12, () => Promise.reject(new Error("failed"))));
  assert.equal(files.size, 0);
  foremand.refused.add("launch");
  await assert.rejects(launch(21));
  assert.deepEqual([files.size, lanes.runningAtRemoval.size], [0, 0]);
});

test("an interruption aborts the webhook in flight, and cleanup sends no other", async (t) => {
  const { launch, during } = stockLanes(t);
  const signals: AbortSignal[] = [];
  const inFlight = Promise.withResolvers<null>();
  t.mock.method(globalThis, "fetch", (_url: unknown, init: RequestInit) => {
    const { signal } = init;
    assert.ok(signal);
    signals.push(signal);
    inFlight.resolve(null);
    const { promise, reject } = Promise.withResolvers<Response>();
    signal.addEventListener("abort", () => {
      reject(new Error("aborted"));
    });

    return promise;
  });
  const launching = assert.rejects(launch(21), isPublicFailure);
  await inFlight.promise;
  interruptCommands();
  await launching;
  const failure = new Error("the scenario failed");
  await assert.rejects(
    during(21, () => Promise.reject(failure)),
    (error) => error === failure,
  );
  assert.deepEqual(
    signals.map(({ aborted }) => aborted),
    [true],
  );
});
