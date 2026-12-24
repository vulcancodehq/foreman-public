import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { parseDocument } from "yaml";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { rows } from "../scripts/packaging/json-fields.ts";
import { promoterFromEnv } from "../scripts/packaging/promotion-record.ts";
import { promoter, sandboxToken } from "./support/release-promotion.ts";

test("the command refuses inexact numbers and other workflows", () => {
  const script = new URL(
    "../scripts/packaging/promote-release.ts",
    import.meta.url,
  );
  for (const [run, attempt, error] of [
    ["0x10", "1", /sandbox-run-id/],
    ["1e5", "1", /sandbox-run-id/],
    ["5", "1e0", /sandbox-run-attempt/],
    ["5", "1", /workflow/],
  ] as const) {
    const { status, stdout, stderr } = spawnSync(
      process.execPath,
      [
        fileURLToPath(script),
        `--sandbox-run-id=${run}`,
        `--sandbox-run-attempt=${attempt}`,
      ],
      { encoding: "utf8", env: { SANDBOX_EVIDENCE_READ_TOKEN: sandboxToken } },
    );
    assert.deepEqual([status, stdout], [1, ""]);
    assert.match(stderr, error);
  }
});

test("only promote-release.yml on main can promote", () => {
  const env = {
    GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/${promoter.workflow}@refs/heads/main`,
    GITHUB_RUN_ID: "111222",
    GITHUB_RUN_ATTEMPT: "1",
    GITHUB_REF: "refs/heads/main",
    GITHUB_SHA: promoter.sha,
  };
  assert.deepEqual(promoterFromEnv(env), promoter);
  for (const workflow of ["ci.yml", "release.yml", "release-binaries.yml"])
    assert.throws(() =>
      promoterFromEnv({
        ...env,
        GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/.github/workflows/${workflow}@refs/heads/main`,
      }),
    );
});

test("the promotion workflow is isolated from signing keys and candidate code", () => {
  const source = readFileSync(
    new URL("../.github/workflows/promote-release.yml", import.meta.url),
    "utf8",
  );
  const workflow = jsonRecord(parseDocument(source).toJS());
  assert.deepEqual(Object.keys(jsonRecord(workflow.on)), ["workflow_dispatch"]);
  assert.deepEqual(workflow.permissions, { contents: "read" });
  const jobs = jsonRecord(workflow.jobs);
  assert.deepEqual(Object.keys(jobs), ["promote"]);
  const job = jsonRecord(jobs.promote);
  assert.partialDeepStrictEqual(job, {
    if: "${{ github.repository == 'vulcancodehq/foreman' && github.ref == 'refs/heads/main' }}",
    environment: "promote",
    "runs-on": "ubuntu-24.04",
    concurrency: { group: "foreman-release-main", "cancel-in-progress": false },
    permissions: { contents: "write" },
  });
  assert.deepEqual(
    [...source.matchAll(/secrets\.(\w+)/g)].map(([, name]) => name),
    ["SANDBOX_EVIDENCE_READ_TOKEN"],
  );
  const steps = rows(job, "steps");
  const [checkout, ...others] = steps.filter(({ uses }) =>
    String(uses).startsWith("actions/checkout"),
  );
  assert.equal(others.length, 0);
  assert.deepEqual(checkout?.with, {
    "fetch-depth": 0,
    "persist-credentials": false,
  });
  for (const { run } of steps)
    assert.doesNotMatch(String(run), /\$\{\{|git (?:checkout|switch|worktree)/);
});
