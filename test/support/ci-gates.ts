import assert from "node:assert/strict";
import { spawnSync, type SpawnSyncReturns } from "node:child_process";
import { parse } from "yaml";
import { isRecord, jsonRecord } from "../../scripts/distribution/json.ts";
import {
  list,
  rows,
  type Fields,
} from "../../scripts/packaging/json-fields.ts";

/** What `needs` reports for a job. An absent job is not in `needs` at all. */
type Result = "success" | "failure" | "cancelled" | "skipped" | "absent";
type Results = Readonly<Record<string, Result>>;

const PUBLIC = "vulcancodehq/foreman-public";
const PRIVATE = "vulcancodehq/foreman";

function ciJob(yaml: string, name: string): Fields {
  const workflow: unknown = parse(yaml);

  return jsonRecord(jsonRecord(jsonRecord(workflow).jobs)[name]);
}

/** A path through CI, and the changes to its results that its gate must accept or refuse. */
interface Gate {
  job: string;
  repository: string;
  /** Every other job that the gate needs was skipped. */
  results: Results;
  accepted: readonly Results[];
  refused: readonly Results[];
}

const UNSUCCESSFUL = ["skipped", "failure", "cancelled", "absent"] as const;

const withoutSuccess = (...jobs: string[]): Results[] =>
  jobs.flatMap((job) => UNSUCCESSFUL.map((result) => ({ [job]: result })));

const VALIDATED = { changes: "success", "repo-checks": "success" } as const;
const RUST = { rust: "success", "rust-linux": "success" } as const;

const GATES: Readonly<Record<string, Gate>> = {
  "public run": {
    job: "check",
    repository: PUBLIC,
    results: {
      ...VALIDATED,
      "macos-e2e": "success",
      "macos-e2e-summary": "success",
    },
    accepted: [{}, RUST, { ...RUST, workflow: "success", formal: "success" }],
    refused: [
      ...withoutSuccess("macos-e2e", "macos-e2e-summary"),
      { "macos-e2e": "skipped", "macos-e2e-summary": "skipped" },
      { "repo-checks": "skipped" },
      { changes: "skipped" },
      { rust: "failure" },
      { "mirror-ci": "success" },
    ],
  },
  "private mirror run": {
    job: "check",
    repository: PRIVATE,
    results: { "mirror-ci": "success" },
    accepted: [{}],
    refused: [
      ...withoutSuccess("mirror-ci"),
      VALIDATED,
      { "repo-checks": "success" },
      { formal: "cancelled" },
      { "macos-e2e": "success" },
      { "macos-e2e-summary": "absent" },
    ],
  },
  "private fallback run": {
    job: "check",
    repository: PRIVATE,
    results: VALIDATED,
    accepted: [{}, RUST],
    refused: [
      { changes: "skipped" },
      { "repo-checks": "skipped" },
      { "repo-checks": "failure" },
      { "mirror-ci": "failure" },
      { "mirror-ci": "success" },
      { formal: "cancelled" },
      { "macos-e2e": "success", "macos-e2e-summary": "success" },
    ],
  },
  "macOS summaries": {
    job: "macos-e2e-summary",
    repository: PUBLIC,
    results: { ...VALIDATED, "macos-e2e": "success" },
    accepted: [{}],
    refused: withoutSuccess("changes", "repo-checks", "macos-e2e"),
  },
};

/** Runs the step that judges `needs` in the shell that Actions uses, with the step's own wiring. */
function gatePasses(
  yaml: string,
  { job: name, repository, results }: Gate,
  changes: Results,
): boolean {
  const job = ciJob(yaml, name);
  const step = rows(job, "steps").find(
    ({ env }) => isRecord(env) && "NEEDS" in env,
  );
  assert.ok(typeof step?.run === "string");
  const needs = list(job, "needs")
    .map(String)
    .map((id) => [id, { ...results, ...changes }[id] ?? "skipped"] as const)
    .filter(([, result]) => result !== "absent")
    .map(([id, result]) => [id, { result, outputs: {} }]);
  const values: Readonly<Record<string, string>> = {
    "${{ toJSON(needs) }}": JSON.stringify(Object.fromEntries(needs)),
    "${{ github.repository }}": repository,
  };
  const env: NodeJS.ProcessEnv = { PATH: process.env.PATH };
  for (const [key, expression] of Object.entries(jsonRecord(step.env))) {
    env[key] = values[String(expression)];
    assert.ok(env[key], `Unknown wiring of ${key}`);
  }
  const { error, status, stderr }: SpawnSyncReturns<string> = spawnSync(
    "bash",
    ["-e", "-c", step.run],
    { encoding: "utf8", env },
  );
  assert.ifError(error);
  assert.equal(stderr, "");

  return status === 0;
}

/** Proves that `check` and `macos-e2e-summary` pass only for a complete validation path. */
export function assertCompletePaths(yaml: string): void {
  assert.equal(ciJob(yaml, "check").if, "${{ !cancelled() }}");
  for (const [name, gate] of Object.entries(GATES))
    for (const [passes, results] of [
      [true, gate.accepted],
      [false, gate.refused],
    ] as const)
      for (const changes of results)
        assert.equal(
          gatePasses(yaml, gate, changes),
          passes,
          `${name} with ${JSON.stringify(changes)}`,
        );
}

const VALIDATION_JOBS = [
  "mirror-ci",
  "changes",
  "repo-checks",
  "workflow",
  "rust",
  "macos-e2e",
  "macos-e2e-summary",
  "rust-linux",
  "formal",
];

export function assertValidationOnly(yaml: string): void {
  const workflow = jsonRecord(parse(yaml));
  const jobs = jsonRecord(workflow.jobs);
  assert.deepEqual(Object.keys(jobs), [...VALIDATION_JOBS, "check"]);
  const gated = list(ciJob(yaml, "check"), "needs");
  assert.equal(gated.length, VALIDATION_JOBS.length);
  assert.deepEqual(new Set(gated), new Set(VALIDATION_JOBS));
  assert.deepEqual(workflow.permissions, { contents: "read" });
  for (const [name, value] of Object.entries(jobs)) {
    const { environment, uses, permissions = {} } = jsonRecord(value);
    assert.deepEqual([environment, uses], [undefined, undefined], name);
    assert.ok(
      !Object.values(jsonRecord(permissions)).includes("write"),
      `${name} can write`,
    );
  }
  assert.deepEqual(
    [...yaml.matchAll(/secrets\.(\w+)/g)].map(([, name]) => name),
    ["MIRROR_PUSH_TOKEN"],
  );
}

export function assertRefusesUngatedJobs(yaml: string): void {
  for (const job of VALIDATION_JOBS) {
    const need = `      - ${job}\n`;
    assert.equal(yaml.split(need).length, 2, job);
    for (const replacement of ["", need + need, `${need}      - other\n`])
      assert.throws(
        () => assertValidationOnly(yaml.replace(need, replacement)),
        assert.AssertionError,
        job,
      );
  }
}
