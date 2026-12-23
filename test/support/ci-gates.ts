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

interface Execution {
  github: { event_name: string; ref: string; repository: string };
  inputs: { local_fallback?: boolean; allow_fallback_release?: boolean };
  needs: Record<string, { result: Result }>;
  cancelled: boolean;
}

function execution(
  event_name: "push" | "workflow_dispatch",
  mirror: Result,
  {
    check = "success",
    cancelled = false,
    ref = "refs/heads/main",
    repository = PRIVATE,
    ...inputs
  }: Execution["inputs"] & {
    check?: Result;
    cancelled?: boolean;
    ref?: string;
    repository?: string;
  } = {},
): Execution {
  return {
    github: { event_name, ref, repository },
    inputs,
    needs: { check: { result: check }, "mirror-ci": { result: mirror } },
    cancelled,
  };
}

const AUTHORIZED = { local_fallback: true, allow_fallback_release: true };

const RELEASED = [
  execution("push", "success"),
  execution("workflow_dispatch", "success"),
  execution("workflow_dispatch", "skipped", AUTHORIZED),
  execution("workflow_dispatch", "skipped", { allow_fallback_release: true }),
];

const HELD = [
  execution("push", "skipped"),
  execution("push", "skipped", AUTHORIZED),
  execution("workflow_dispatch", "skipped"),
  execution("workflow_dispatch", "skipped", { local_fallback: true }),
  execution("workflow_dispatch", "skipped", {
    local_fallback: true,
    allow_fallback_release: false,
  }),
  ...UNSUCCESSFUL.flatMap((check) => [
    execution("push", "success", { check }),
    execution("workflow_dispatch", "skipped", { ...AUTHORIZED, check }),
  ]),
  execution("push", "success", { cancelled: true }),
  execution("push", "success", { ref: "refs/heads/feature" }),
  execution("push", "success", { repository: PUBLIC }),
];

/**
 * Evaluates a job's `if` for each execution. In jq, `==`, `and` and `or` have the same meaning and
 * precedence as `==`, `&&` and `||` in an Actions expression.
 */
function evaluateCondition(
  condition: unknown,
  executions: readonly Execution[],
): unknown[] {
  const expression = /^\$\{\{ (.*) \}\}$/.exec(String(condition))?.[1];
  assert.ok(expression);
  const program = expression
    .replaceAll("!cancelled()", "(.cancelled | not)")
    .replaceAll("&&", "and")
    .replaceAll("||", "or")
    .replaceAll("'", '"')
    .replace(
      /\b(?:github|inputs|needs)(?:\.[\w-]+)+/g,
      (path) =>
        `.${path
          .split(".")
          .map((key) => `["${key}"]`)
          .join("")}`,
    );
  const { error, status, stdout, stderr }: SpawnSyncReturns<string> = spawnSync(
    "jq",
    ["-c", program],
    {
      encoding: "utf8",
      input: executions.map((run) => JSON.stringify(run)).join("\n"),
    },
  );
  assert.ifError(error);
  assert.equal(status, 0, stderr);

  return stdout
    .trim()
    .split("\n")
    .map((line): unknown => JSON.parse(line));
}

/** Proves that `check` and `macos-e2e-summary` pass only for a complete validation path. */
export function assertCompletePaths(yaml: string): void {
  assert.equal(ciJob(yaml, "check").if, "${{ always() }}");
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

/** Proves that a release needs a public run, or a manual run that authorizes the fallback. */
export function assertReleaseHold(yaml: string): void {
  const { needs, if: condition } = ciJob(yaml, "release");
  assert.deepEqual(needs, ["check", "mirror-ci"]);
  for (const [released, executions] of [
    [true, RELEASED],
    [false, HELD],
  ] as const)
    assert.deepEqual(
      evaluateCondition(condition, executions),
      executions.map(() => released),
    );
}
