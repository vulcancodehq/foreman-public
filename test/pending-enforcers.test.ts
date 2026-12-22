import assert from "node:assert/strict";
import { test } from "node:test";
import {
  GhError,
  checkPendingEnforcers,
  run,
} from "../scripts/check-pending-enforcers.ts";

const table = (enforcer: string): string =>
  `Prose mentions pending: #99.\n| Rule | Enforcer |\n| --- | --- |\n| Never lose \\| evidence. | ${enforcer} |`;

test("pending rows report closed or missing issues and malformed references", () => {
  for (const { enforcer, state, reason } of [
    { enforcer: "pending: #12", state: "CLOSED", reason: "closed" },
    { enforcer: "pending: #12", state: "OPEN", reason: null },
    { enforcer: "pending: #12", state: "MISSING", reason: "missing" },
    { enforcer: " pending:   #12 ", state: "CLOSED", reason: "closed" },
    { enforcer: "pending: #0", state: "OPEN", reason: "malformed" },
    { enforcer: "pending: later", state: "OPEN", reason: "malformed" },
    { enforcer: "pending: #12 trailing", state: "OPEN", reason: "malformed" },
    { enforcer: "judgement", state: "CLOSED", reason: null },
  ] as const) {
    const findings = checkPendingEnforcers(
      table(enforcer),
      new Map([[12, state]]),
    );
    assert.deepEqual(
      findings.map((finding) => finding.reason),
      reason ? [reason] : [],
      enforcer,
    );
    if (reason) assert.equal(findings[0]!.rule, "Never lose | evidence.");
  }
});

test("the check reads each distinct pending issue once and reports every closed row", async () => {
  const reads: Array<[string, number]> = [];
  const output: string[] = [];
  const code = await run([], {
    readTable: async () =>
      `${table("pending: #12")}\n| Never retry. | pending: #12 |\n| Never write. | pending: #13 |`,
    fetchIssue: async (repo, number) => {
      reads.push([repo, number]);

      return { state: number === 12 ? "CLOSED" : "OPEN" };
    },
    out: (line) => output.push(line),
    error: assert.fail,
  });
  assert.equal(code, 1);
  assert.deepEqual(reads, [
    ["vulcancodehq/foreman", 12],
    ["vulcancodehq/foreman", 13],
  ]);
  assert.ok(
    output.some(
      (line) => line.includes("#12") && line.includes("Never lose | evidence."),
    ),
  );
  assert.ok(
    output.some(
      (line) => line.includes("#12") && line.includes("Never retry."),
    ),
  );
  assert.ok(output.every((line) => !line.includes("Never write.")));
});

test("the check distinguishes findings, successful reads, usage and runtime failures", async () => {
  for (const { args, failure, expected } of [
    { args: ["example/synthetic"], failure: null, expected: 0 },
    { args: [], failure: new GhError("not found", 404), expected: 1 },
    { args: [], failure: new GhError("unauthorized", 401), expected: 2 },
    { args: [], failure: new Error("network unavailable"), expected: 2 },
    { args: ["bad"], failure: null, expected: 2 },
    { args: ["./repo"], failure: null, expected: 2 },
    { args: ["owner/.."], failure: null, expected: 2 },
    { args: ["--json"], failure: null, expected: 2 },
    { args: ["example/synthetic", "extra"], failure: null, expected: 2 },
  ]) {
    const code = await run(args, {
      readTable: async () => table("pending: #12"),
      fetchIssue: async (repo) => {
        assert.equal(repo, args[0] ?? "vulcancodehq/foreman");
        if (failure) throw failure;

        return { state: "OPEN" };
      },
      out: () => {},
      error: () => {},
    });
    assert.equal(code, expected, JSON.stringify(args));
  }
});
