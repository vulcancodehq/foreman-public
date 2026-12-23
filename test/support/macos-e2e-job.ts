import assert from "node:assert/strict";
import { parseDocument } from "yaml";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { rows, type Fields } from "../../scripts/packaging/json-fields.ts";
import { PATH_STEP } from "./native-build-workflows.ts";

const JOB_LIMIT = 40;
const PREPARE =
  'node scripts/macos-e2e/run.ts prepare --suite all --artifacts "$RUNNER_TEMP/foreman-e2e-artifacts"';
const RUN =
  'node scripts/macos-e2e/run.ts run --suite all --artifacts "$RUNNER_TEMP/foreman-e2e-artifacts" --home "$RUNNER_TEMP/foreman-e2e-home" --summary "$RUNNER_TEMP/foreman-e2e-summary.json"';

function parseJobs(yaml: string): Fields {
  const document = parseDocument(yaml);
  assert.deepEqual(document.errors, []);
  const { env, defaults, jobs } = jsonRecord(document.toJS());
  assert.deepEqual([env, defaults], [undefined, undefined]);

  return jsonRecord(jobs);
}

const joinContinuations = ({ run, ...step }: Fields): Fields =>
  typeof run === "string"
    ? { ...step, run: run.replace(/ *\\\n */g, " ").trimEnd() }
    : step;

function approvedSteps(buildWorkflow: string, limits: number[]): Fields[] {
  const build = jsonRecord(parseJobs(buildWorkflow).build);
  const uses = rows(build, "steps").flatMap((step) => step.uses ?? []);

  const pinned = (action: string) =>
    uses.find((ref) => typeof ref === "string" && ref.startsWith(`${action}@`));

  return [
    {
      uses: pinned("actions/checkout"),
      with: { "persist-credentials": false },
    },
    {
      uses: pinned("actions/setup-node"),
      with: { "node-version-file": ".node-version" },
    },
    PATH_STEP,
    {
      uses: pinned("dtolnay/rust-toolchain"),
      with: { toolchain: "1.100.1" },
    },
    {
      name: "Prepare offline macOS E2E artifacts",
      "timeout-minutes": limits[0],
      run: PREPARE,
    },
    {
      name: "Run offline macOS E2E suite",
      "timeout-minutes": limits[1],
      env: { FOREMAN_MACOS_E2E_DISPOSABLE_HOST: "1" },
      run: RUN,
    },
    {
      if: "always()",
      uses: pinned("actions/upload-artifact"),
      with: {
        name: "macos-e2e-summary-shard-1",
        path: "${{ runner.temp }}/foreman-e2e-summary.json",
        "if-no-files-found": "warn",
        "retention-days": 1,
      },
    },
  ];
}

function verifyShadowJob(yaml: string, buildWorkflow: string): void {
  const jobs = parseJobs(yaml);
  const { steps: _, ...job } = jsonRecord(jobs["macos-e2e"]);
  assert.deepEqual(job, {
    needs: ["changes", "repo-checks"],
    if: "${{ !cancelled() && github.repository == 'vulcancodehq/foreman-public' && needs.changes.result == 'success' && (github.event_name == 'push' || github.event_name == 'workflow_dispatch') }}",
    "runs-on": "macos-15",
    "timeout-minutes": JOB_LIMIT,
    "continue-on-error": true,
    permissions: { contents: "read" },
  });
  for (const [name, other] of Object.entries(jobs))
    assert.ok(
      ![jsonRecord(other).needs].flat().includes("macos-e2e"),
      `${name} waits for the shadow job`,
    );
  const steps = rows(jsonRecord(jobs["macos-e2e"]), "steps");
  const limits = steps
    .filter(({ run }) => String(run).includes("macos-e2e"))
    .map((step) => Number(step["timeout-minutes"]));
  assert.deepEqual(
    steps.map(joinContinuations),
    approvedSteps(buildWorkflow, limits).map(joinContinuations),
  );
  assert.ok(
    limits.reduce((sum, limit) => sum + limit, 0) < JOB_LIMIT,
    "The steps must time out before the job does",
  );
}

const SUMMARY_PATH = "$RUNNER_TEMP/foreman-e2e-summary.json";
const PREPARE_STEP = "- name: Prepare offline macOS E2E artifacts\n";
const RUN_STEP = "- name: Run offline macOS E2E suite\n";
const OPT_IN = 'FOREMAN_MACOS_E2E_DISPOSABLE_HOST: "1"\n';

const CHANGES: readonly (readonly [string | RegExp, string])[] = [
  ["$RUNNER_TEMP/foreman-e2e-home", SUMMARY_PATH],
  ["$RUNNER_TEMP/foreman-e2e-artifacts", SUMMARY_PATH],
  [/(?<=run \\\n.*\n.*)\$RUNNER_TEMP\/foreman-e2e-artifacts/, SUMMARY_PATH],
  [SUMMARY_PATH, "$RUNNER_TEMP/foreman-e2e-home/summary.json"],
  ["}}/foreman-e2e-summary.json", "}}/foreman-e2e-home/diagnostics.ndjson"],
  [RUN_STEP, `${RUN_STEP}        if: \${{ false }}\n`],
  [PREPARE_STEP, `${PREPARE_STEP}        if: always()\n`],
  ["run.ts run \\\n", "run.ts run --scenario stock-provision-and-upgrade \\\n"],
  ["run: node", "run: FOREMAN_MACOS_E2E_DISPOSABLE_HOST=1 node"],
  [PREPARE_STEP, `${PREPARE_STEP}        env:\n          ${OPT_IN}`],
  [/(?<=foreman-e2e-summary\.json"\n)/, "          curl example.com\n"],
  [OPT_IN, `${OPT_IN}          GH_TOKEN: \${{ github.token }}\n`],
  [/(?<=checkout@)\w+/, "0".repeat(40)],
  ["persist-credentials: false", "persist-credentials: true"],
  [RUN_STEP, `- uses: actions/cache@${"0".repeat(40)}\n      ${RUN_STEP}`],
  ["continue-on-error: true", "continue-on-error: false"],
  ["contents: read", "contents: write"],
  ["timeout-minutes: 22", "timeout-minutes: 30"],
  ["        timeout-minutes: 14\n", ""],
  ["rust-linux, formal]", "rust-linux, formal, macos-e2e]"],
];

/** Accepts the shadow job in `yaml`, and proves that each unsafe change to it is refused. */
export function assertOnlyShadowJob(yaml: string, buildWorkflow: string): void {
  verifyShadowJob(yaml, buildWorkflow);
  const start = yaml.indexOf("  macos-e2e:\n");
  for (const [before, after] of CHANGES) {
    const job = yaml.slice(start);
    const changed = job.replace(before, () => after);
    assert.notEqual(changed, job, `Nothing matches ${String(before)}`);
    const mutated = yaml.slice(0, start) + changed;
    assert.deepEqual(parseDocument(mutated).errors, []);
    assert.throws(
      () => {
        verifyShadowJob(mutated, buildWorkflow);
      },
      { name: "AssertionError" },
      `Accepted ${after} in place of ${String(before)}`,
    );
  }
}
