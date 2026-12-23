import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import {
  mkdirSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { test, type TestContext } from "node:test";
import { USERS } from "../scripts/macos-e2e/lib/accounts.ts";
import { PublicFailure } from "../scripts/macos-e2e/lib/failure.ts";
import { planScenarios, suiteOf } from "../scripts/macos-e2e/lib/plan.ts";
import {
  DELEGATED_SCENARIO,
  emptySummary,
  type RunSummary,
} from "../scripts/macos-e2e/lib/summary.ts";
import { verifySummaries } from "../scripts/macos-e2e/verify-summary.ts";
import { temporaryDirectory } from "./support/macos-e2e.ts";

const VERIFIER = resolve(
  import.meta.dirname,
  "../scripts/macos-e2e/verify-summary.ts",
);
const FILE = "foreman-e2e-summary.json";
const PLANNED = planScenarios([], "all");
const STOCK = planScenarios([], "stock");
const LOOPBACK = planScenarios([], "loopback");
const DELEGATED = { ok: true, assertion_count: 2, failed_count: 0 };

const shardName = (index: number) => `macos-e2e-summary-shard-${index + 1}`;

function shard(ids: readonly string[] = PLANNED): RunSummary {
  return {
    ...emptySummary({ previous: "0.1.0", current: "0.320.1" }, suiteOf(ids)),
    scenarios: ids.map((id) => ({
      id,
      status: "passed",
      duration_ms: 5,
      assertions: ["first", "second"].map((name) => ({ id: name, ok: true })),
    })),
    offline: {
      verified: true,
      verified_accounts: Object.values(USERS).sort(),
      unexpected_blocked_packets: 0,
    },
    ...(ids.includes(DELEGATED_SCENARIO) && {
      delegated_acceptance: DELEGATED,
    }),
  };
}

function writeShards(t: TestContext, contents: readonly string[]): string {
  const root = temporaryDirectory(t);
  contents.forEach((content, index) => {
    mkdirSync(join(root, shardName(index)));
    writeFileSync(join(root, shardName(index), FILE), content);
  });

  return root;
}

const writeSummaries = (t: TestContext, summaries: readonly unknown[]) =>
  writeShards(
    t,
    summaries.map((summary) => JSON.stringify(summary)),
  );

const UNTRUSTED = "untrusted";

function assertRefused(root: string, shards: number): void {
  const verdict = verifySummaries(root, shards);
  assert.ok(!verdict.ok);
  assert.ok(verdict.problems.length > 0);
  assert.ok(!verdict.problems.join("\n").includes(UNTRUSTED));
}

test("the summary verifier accepts one or two shards that cover the plan once", (t) => {
  for (const summaries of [
    [shard()],
    [shard(STOCK), shard(LOOPBACK)],
    [shard(LOOPBACK), shard(STOCK)],
  ])
    assert.deepEqual(
      verifySummaries(writeSummaries(t, summaries), summaries.length),
      { ok: true, scenarios: 6, assertions: 12, durationMs: 30 },
    );
});

const FIRST_SHARD = shardName(0);
const FIRST_FILE = join(FIRST_SHARD, FILE);

function link(root: string, entry: string, t: TestContext): void {
  const target = join(temporaryDirectory(t), "target");
  renameSync(join(root, entry), target);
  symlinkSync(target, join(root, entry));
}

type LayoutChange = (root: string, t: TestContext) => void;

const LAYOUTS: Readonly<Record<string, LayoutChange>> = {
  "a missing shard": (root) => {
    rmSync(join(root, FIRST_SHARD), { recursive: true });
  },
  "an extra shard": (root) => {
    mkdirSync(join(root, shardName(1)));
  },
  "a linked shard": (root, t) => {
    link(root, FIRST_SHARD, t);
  },
  "a summary outside its shard directory": (root) => {
    renameSync(join(root, FIRST_FILE), join(root, FILE));
    rmSync(join(root, FIRST_SHARD), { recursive: true });
  },
  "a missing summary": (root) => {
    rmSync(join(root, FIRST_FILE));
  },
  "a linked summary": (root, t) => {
    link(root, FIRST_FILE, t);
  },
  "a directory in place of the summary": (root) => {
    rmSync(join(root, FIRST_FILE));
    mkdirSync(join(root, FIRST_FILE));
  },
  "an extra file": (root) => {
    writeFileSync(join(root, FIRST_SHARD, UNTRUSTED), "");
  },
};

test("the summary verifier refuses any other layout", async (t) => {
  for (const [name, change] of Object.entries(LAYOUTS))
    await t.test(name, (t) => {
      const root = writeSummaries(t, [shard()]);
      change(root, t);
      assertRefused(root, 1);
    });
  assertRefused(writeSummaries(t, [shard()]), 2);
  const linked = join(temporaryDirectory(t), "link");
  symlinkSync(writeSummaries(t, [shard()]), linked);
  for (const path of [linked, `${linked}/`])
    assert.throws(() => verifySummaries(path, 1), PublicFailure);
});

test("the summary verifier refuses a shard count that is not an integer from 1 to 99", (t) => {
  const empty = temporaryDirectory(t);
  const partial = writeSummaries(t, [shard(STOCK)]);
  for (const count of [-1, 0, NaN, 0.5, 1.5, 100, Infinity])
    for (const root of [empty, partial])
      assert.throws(
        () => verifySummaries(root, count),
        PublicFailure,
        String(count),
      );
});

const [FIRST, ...OTHERS] = shard().scenarios;

const withScenario = (change: object) => ({
  ...shard(),
  scenarios: [{ ...FIRST, ...change }, ...OTHERS],
});

const withOffline = (change: object) => ({
  ...shard(),
  offline: { ...shard().offline, ...change },
});

const withDelegated = (change: object) => ({
  ...shard(),
  delegated_acceptance: { ...DELEGATED, ...change },
});

const withVersions = (previous: unknown, current: unknown) => ({
  ...shard(),
  versions: { previous, current },
});

const { delegated_acceptance: _, ...UNDELEGATED } = shard();
const ACCOUNTS = Object.values(USERS);

const OVERSIZED = `${"9".repeat(309)}.0.0`;

const REFUSED: Readonly<Record<string, readonly unknown[]>> = {
  "a missing scenario": [{ ...shard(), scenarios: OTHERS }],
  "a scenario repeated within a shard": [
    { ...shard(), scenarios: [FIRST, FIRST, ...OTHERS] },
  ],
  "a scenario repeated across shards": [shard(), shard(STOCK.slice(0, 1))],
  "a shard without scenarios": [shard(), shard([])],
  "an unknown scenario": [withScenario({ id: UNTRUSTED })],
  "a skipped scenario": [{ ...shard(), skipped: STOCK.slice(0, 1) }],
  "an unknown skipped scenario": [{ ...shard(), skipped: [UNTRUSTED] }],
  "a failed scenario": [withScenario({ status: "failed" })],
  "an unknown status": [withScenario({ status: UNTRUSTED })],
  "no assertions": [withScenario({ assertions: [] })],
  "a failing assertion": [
    withScenario({ assertions: [{ id: "holds", ok: false }] }),
  ],
  "a repeated assertion": [
    withScenario({
      assertions: [
        { id: "holds", ok: true },
        { id: "holds", ok: true },
      ],
    }),
  ],
  "an assertion that is only truthy": [
    withScenario({ assertions: [{ id: "holds", ok: 1 }] }),
  ],
  "an assertion ID with a line break": [
    withScenario({
      assertions: [{ id: `x\n::error::${UNTRUSTED}`, ok: false }],
    }),
  ],
  "a negative duration": [withScenario({ duration_ms: -1 })],
  "a fractional duration": [withScenario({ duration_ms: 0.5 })],
  "no delegated acceptance": [UNDELEGATED],
  "a failed delegated acceptance": [withDelegated({ ok: false })],
  "an empty delegated acceptance": [withDelegated({ assertion_count: 0 })],
  "a failing delegated assertion": [withDelegated({ failed_count: 1 })],
  "a null delegated acceptance": [{ ...shard(), delegated_acceptance: null }],
  "delegated acceptance in another shard": [
    { ...shard(STOCK), delegated_acceptance: DELEGATED },
    shard(LOOPBACK),
  ],
  "an unverified fence": [withOffline({ verified: false })],
  "a missing account": [withOffline({ verified_accounts: ACCOUNTS.slice(1) })],
  "a repeated account": [
    withOffline({ verified_accounts: [...ACCOUNTS, ACCOUNTS[0]] }),
  ],
  "an unknown account": [
    withOffline({ verified_accounts: [...ACCOUNTS, UNTRUSTED] }),
  ],
  "a blocked packet": [withOffline({ unexpected_blocked_packets: 1 })],
  "a run failure": [{ ...shard(), failures: ["teardown"] }],
  "an unknown run failure": [{ ...shard(), failures: [UNTRUSTED] }],
  "an unknown field": [{ ...shard(), [UNTRUSTED]: 1 }],
  "an unknown nested field": [withOffline({ [UNTRUSTED]: 1 })],
  "an unknown assertion field": [
    withScenario({
      assertions: [{ id: "holds", ok: true, detail: UNTRUSTED }],
    }),
  ],
  "a missing field": [{ ...shard(), skipped: undefined }],
  "another format": [{ ...shard(), format: 2 }],
  "another suite": [{ ...shard(), suite: UNTRUSTED }],
  "an invalid version": [withVersions("0.1.0", `0.320.1-${UNTRUSTED}`)],
  "identical versions": [withVersions("0.1.0", "0.1.0")],
  "versions out of order": [withVersions("0.320.1", "0.1.0")],
  "identical oversized versions": [withVersions(OVERSIZED, OVERSIZED)],
  "a list in place of a summary": [[]],
};

test("the summary verifier refuses every incomplete, failed or unexpected result", async (t) => {
  for (const [name, summaries] of Object.entries(REFUSED))
    await t.test(name, (t) => {
      assertRefused(writeSummaries(t, summaries), summaries.length);
    });
});

const runVerifier = (args: string[]) =>
  new Promise<{ status: unknown; stdout: string; stderr: string }>((done) => {
    execFile(process.execPath, [VERIFIER, ...args], (error, stdout, stderr) => {
      done({ status: error?.code ?? 0, stdout, stderr });
    });
  });

test("the summary verifier exits with 0, 1 or 2 and repeats no untrusted text", async (t) => {
  const valid = writeSummaries(t, [shard()]);
  const unknown = writeSummaries(t, [withScenario({ id: UNTRUSTED })]);
  const oversized = writeSummaries(t, [withVersions(OVERSIZED, OVERSIZED)]);
  const malformed = writeShards(t, [UNTRUSTED]);
  const cases: [number, string[]][] = [
    [0, ["--shards", "1", "--dir", valid]],
    [1, ["--shards", "1", "--dir", unknown]],
    [1, ["--shards", "1", "--dir", oversized]],
    [2, ["--shards", "1", "--dir", malformed]],
    [2, ["--shards", "1", "--dir", join(valid, "missing")]],
    [2, ["--shards", "0", "--dir", valid]],
    [2, ["--shards", "1e0", "--dir", valid]],
    [2, ["--shards", "1"]],
  ];
  await Promise.all(
    cases.map(async ([expected, args]) => {
      const { status, stdout, stderr } = await runVerifier(args);
      assert.equal(status, expected, stderr);
      const [used, unused] =
        expected === 0 ? [stdout, stderr] : [stderr, stdout];
      assert.notEqual(used, "");
      assert.equal(unused, "");
      assert.ok(!used.includes(UNTRUSTED));
    }),
  );
});
