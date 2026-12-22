import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { test } from "node:test";
import report, {
  runTests,
  selectTestFiles,
  watchParent,
} from "../scripts/test-runner.ts";
import type { TestEvent } from "node:test/reporters";

test("group selection partitions discovered files and preserves node options", () => {
  const all = ["test/c.test.ts", "test/a.test.ts", "test/b.test.ts"];
  const serial = ["test/b.test.ts"];
  const options = ["--import", "./hermetic.ts", "--test-shard=1/2"];
  for (const [args, expected] of [
    [options, options],
    [
      ["--group=shared", ...options],
      [...options, "test/a.test.ts", "test/c.test.ts"],
    ],
    [
      ["--group=serial", ...options],
      [...options, "--test-concurrency=1", "test/b.test.ts"],
    ],
    [
      ["--group=shared", "--exclude=test/a.test.ts", ...options],
      [...options, "test/c.test.ts"],
    ],
    [
      ["--group=serial", "--test-concurrency=8"],
      ["--test-concurrency=8", "--test-concurrency=1", "test/b.test.ts"],
    ],
  ])
    assert.deepEqual(selectTestFiles(args!, all, serial), expected);
  assert.deepEqual(all, ["test/c.test.ts", "test/a.test.ts", "test/b.test.ts"]);
  for (const args of [
    ["--group=unknown"],
    ["--group=shared", "--group=serial"],
    ["--group=serial", "--exclude=test/b.test.ts"],
  ])
    assert.throws(() => selectTestFiles(args, all, serial));
});

function fixture() {
  const child = Object.assign(new EventEmitter(), { pid: 12345 });
  const kills: [number, string][] = [];
  const timers: { fn: () => void; ms: number }[] = [];
  const launches: unknown[][] = [];
  const deps = {
    spawn: (...args: unknown[]) => {
      launches.push(args);

      return child;
    },
    kill: (pid: number, signal: string) => {
      kills.push([pid, signal]);
    },
    schedule: (fn: () => void, ms: number) => {
      const timer = { fn, ms };
      timers.push(timer);
    },
  };

  return { child, deps, kills, timers, launches };
}

test("a reported test timeout kills the entire runner group after a fixed grace and fails the run", async () => {
  const f = fixture();
  const result = runTests(
    [
      "--test-shard=1/2",
      "--test-concurrency=2",
      "--import",
      "./hermetic.ts",
      "hung.test.ts",
    ],
    f.deps,
  );
  f.child.emit("message", { type: "test-timeout" });
  f.child.emit("message", { type: "test-timeout" });
  assert.equal(f.timers.length, 1);
  assert.equal(f.timers[0]!.ms, 1000);
  assert.deepEqual(f.kills, []);
  f.timers[0]!.fn();
  assert.deepEqual(f.kills, [[-12345, "SIGKILL"]]);
  f.child.emit("close", null, "SIGKILL");
  assert.equal(await result, 1);
  const [executable, argv, options] = f.launches[0]!;
  assert.equal(executable, process.execPath);
  assert.deepEqual((argv as string[]).slice(-5), [
    "--test-shard=1/2",
    "--test-concurrency=2",
    "--import",
    "./hermetic.ts",
    "hung.test.ts",
  ]);
  assert.ok((argv as string[]).includes("--test-timeout=120000"));
  assert.deepEqual(options, {
    detached: true,
    stdio: ["inherit", "inherit", "inherit", "ipc"],
  });
});

for (const code of [0, 1, 2]) {
  test(`a run without a timeout preserves exit status ${code}`, async () => {
    const f = fixture();
    const result = runTests([], f.deps);
    f.child.emit("message", { type: "unrelated" });
    f.child.emit("close", code, null);
    assert.equal(await result, code);
    assert.deepEqual(f.timers, []);
    assert.deepEqual(f.kills, []);
  });
}

test("a timed-out runner that exits during the grace still fails and its remaining group is killed", async () => {
  const f = fixture();
  const result = runTests([], f.deps);
  f.child.emit("message", { type: "test-timeout" });
  f.child.emit("close", 0, null);
  f.timers[0]!.fn();
  assert.equal(await result, 1);
  assert.deepEqual(f.kills, [[-12345, "SIGKILL"]]);
});

test("a child launch failure rejects the run", async () => {
  const f = fixture();
  const result = runTests([], f.deps);
  const failure = new Error("cannot spawn runner");
  f.child.emit("error", failure);
  await assert.rejects(result, failure);
});

test("a signal exit without a reported timeout fails the run", async () => {
  const f = fixture();
  const result = runTests([], f.deps);
  f.child.emit("close", null, "SIGTERM");
  assert.equal(await result, 1);
});

test("interrupts are forwarded to the whole test runner group", async () => {
  const f = fixture();
  const result = runTests([], f.deps);
  process.emit("SIGINT");
  process.emit("SIGTERM");
  process.emit("SIGHUP");
  assert.deepEqual(f.kills, [
    [-12345, "SIGINT"],
    [-12345, "SIGTERM"],
    [-12345, "SIGHUP"],
  ]);
  f.child.emit("close", null, "SIGTERM");
  assert.equal(await result, 1);
});

test("a group already gone when the watchdog fires still reports the timeout as failure", async () => {
  const f = fixture();
  const result = runTests([], {
    ...f.deps,
    kill: () => {
      throw Object.assign(new Error("gone"), { code: "ESRCH" });
    },
  });
  f.child.emit("message", { type: "test-timeout" });
  f.timers[0]!.fn();
  f.child.emit("close", 0, null);
  assert.equal(await result, 1);
});

test("a runner whose parent disappears terminates its own group", () => {
  const parent = Object.assign(new EventEmitter(), { connected: true });
  let killed = 0;
  const cleanup = watchParent(parent, () => {
    killed++;
  });
  parent.emit("disconnect");
  parent.emit("disconnect");
  assert.equal(killed, 1);
  cleanup();
});

test("an inactive parent-disconnect guard ignores later disconnects", () => {
  const parent = Object.assign(new EventEmitter(), { connected: true });
  let killed = false;
  const cleanup = watchParent(parent, () => {
    killed = true;
  });
  cleanup();
  parent.emit("disconnect");
  assert.equal(killed, false);
});

test("a runner whose parent is already disconnected terminates immediately", () => {
  const parent = Object.assign(new EventEmitter(), { connected: false });
  let killed = 0;
  const cleanup = watchParent(parent, () => {
    killed++;
  });
  assert.equal(killed, 1);
  parent.emit("disconnect");
  assert.equal(killed, 1);
  cleanup();
});

test("execution-ordered timeout completion names the test and signals without waiting for ordered failure output", async (t) => {
  const originalSend = process.send;
  const originalConnected = process.connected;
  process.connected = true;
  const messages: unknown[] = [];
  process.send = ((message: unknown) => {
    messages.push(message);

    return true;
  }) as typeof process.send;

  t.after(() => {
    process.send = originalSend;
    process.connected = originalConnected;
  });

  const output: string[] = [];
  t.mock.method(process.stderr, "write", (chunk: string) => {
    output.push(chunk);

    return true;
  });
  const details = {
    passed: false,
    duration_ms: 120000,
    error: Object.assign(new Error("test timed out after 120000ms"), {
      failureType: "testTimeoutFailure",
      cause: undefined,
    }),
  };
  const timedOut: Extract<TestEvent, { type: "test:complete" }> = {
    type: "test:complete",
    data: {
      name: "later file never settles",
      nesting: 0,
      testId: 2,
      parentId: undefined,
      testNumber: 2,
      tags: [],
      details,
    },
  };

  async function* events(): AsyncGenerator<TestEvent> {
    yield timedOut;
    assert.deepEqual(messages, [{ type: "test-timeout" }]);
    assert.match(
      output.join(""),
      /later file never settles.*test timed out after 120000ms/,
    );
    yield {
      ...timedOut,
      data: {
        ...timedOut.data,
        details: {
          passed: false,
          duration_ms: 1,
          error: Object.assign(new Error("assertion failed"), {
            failureType: "testCodeFailure",
            cause: undefined,
          }),
        },
      },
    };
  }

  const chunks = [];
  for await (const chunk of report(events())) chunks.push(chunk);
  assert.ok(chunks.length > 0);
  assert.equal(messages.length, 1);
});

for (const count of [0, 3, 23]) {
  test(`the reporter appends up to 20 slowest individual tests after TAP for ${count} tests`, async () => {
    const completed = Array.from({ length: count }, (_, index) => ({
      type: index % 2 === 0 ? ("test:pass" as const) : ("test:fail" as const),
      data: {
        name: `test ${index}`,
        file: `/synthetic/tests-${index % 2}.test.ts`,
        nesting: index % 2,
        testId: index + 1,
        parentId: undefined,
        testNumber: index + 1,
        tags: [],
        details: {
          duration_ms: index + 0.25,
          error: Object.assign(new Error("synthetic failure"), {
            cause: undefined,
          }),
        },
      },
    }));

    async function* events(): AsyncGenerator<TestEvent> {
      yield {
        type: "test:pass",
        data: {
          name: "suite",
          nesting: 0,
          testId: count + 1,
          parentId: undefined,
          testNumber: count + 1,
          tags: [],
          details: { duration_ms: 9999, type: "suite" },
        },
      };
      for (const event of completed) {
        yield {
          type: "test:complete",
          data: {
            ...event.data,
            details: { ...event.data.details, passed: true },
          },
        };
        yield event;
      }
      yield {
        type: "test:complete",
        data: {
          name: "file wrapper",
          nesting: 0,
          testId: 1,
          parentId: undefined,
          testNumber: 1,
          tags: [],
          details: { passed: true, duration_ms: 99999 },
        },
      };
      yield {
        type: "test:diagnostic",
        data: { nesting: 0, message: "TAP finished", level: "info" },
      };
    }

    let output = "";
    for await (const chunk of report(events())) output += chunk;
    const summary = output.slice(output.indexOf("# Slowest tests"));
    assert.ok(
      output.indexOf("# Slowest tests") > output.indexOf("# TAP finished"),
    );
    const rows = summary.trimEnd().split("\n").slice(1);
    assert.equal(rows.length, Math.min(count, 20));
    for (const [rank, row] of rows.entries()) {
      const expected = completed[count - rank - 1]!.data;
      assert.ok(row.startsWith("# "));
      assert.ok(row.includes(`${expected.details.duration_ms} ms`));
      assert.ok(row.includes(expected.file));
      assert.ok(row.includes(expected.name));
    }
    assert.ok(!summary.includes("suite"));
  });
}

test("the slowest-test summary preserves full names and escapes embedded line breaks", async () => {
  async function* events(): AsyncGenerator<TestEvent> {
    yield {
      type: "test:pass",
      data: {
        name: "child\nname",
        classname: "parent",
        file: "/synthetic/file\nname.test.ts",
        nesting: 1,
        testId: 2,
        parentId: 1,
        testNumber: 1,
        tags: [],
        details: { passed: true, duration_ms: 1.5 },
      },
    } as TestEvent;
  }

  let output = "";
  for await (const chunk of report(events())) output += chunk;
  const summary = output.slice(output.indexOf("# Slowest tests"));
  assert.ok(summary.includes(JSON.stringify("parent > child\nname")));
  assert.ok(summary.includes(JSON.stringify("/synthetic/file\nname.test.ts")));
  assert.equal(summary.trimEnd().split("\n").length, 2);
});
