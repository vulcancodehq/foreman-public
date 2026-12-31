import assert from "node:assert/strict";
import { parseDocument } from "yaml";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { rows, type Fields } from "../../scripts/packaging/json-fields.ts";
import { PATH_STEP } from "./native-build-workflows.ts";

const JOB_LIMIT = 40;
const PNPM_SETUP = "pnpm/action-setup@ea17c68df8912ef543352723c149a84f56e3d413";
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

export interface ReleaseWorkflows {
  build: string;
  release: string;
}

type Pinned = (action: string) => string;

/** Finds each action at the commit that the release workflows already pin. */
function pinnedActions({ build, release }: ReleaseWorkflows): Pinned {
  const uses = [parseJobs(build).build, parseJobs(release).publish]
    .flatMap((job) => rows(jsonRecord(job), "steps"))
    .map(({ uses }) => String(uses));

  return (action) => {
    const pinned = uses.find((ref) => ref.startsWith(`${action}@`));
    assert.ok(pinned, `No release workflow pins ${action}`);

    return pinned;
  };
}

const checkoutSteps = (pinned: Pinned, ...setup: Fields[]): Fields[] => [
  {
    uses: pinned("actions/checkout"),
    with: { "persist-credentials": false },
  },
  ...setup,
  {
    uses: pinned("actions/setup-node"),
    with: { "node-version-file": ".node-version" },
  },
];

function suiteSteps(pinned: Pinned, limits: number[]): Fields[] {
  return [
    ...checkoutSteps(pinned, { uses: PNPM_SETUP }),
    PATH_STEP,
    {
      uses: pinned("dtolnay/rust-toolchain"),
      with: { toolchain: "1.100.1" },
    },
    { run: "pnpm install --frozen-lockfile" },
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
        "if-no-files-found": "error",
        "retention-days": 1,
      },
    },
  ];
}

const summarySteps = (pinned: Pinned): Fields[] => [
  ...checkoutSteps(pinned),
  {
    name: "Require every upstream job to succeed",
    env: { NEEDS: "${{ toJSON(needs) }}" },
    run: `jq -e 'all(.["changes", "repo-checks", "macos-e2e"]; .result == "success")' <<<"$NEEDS"`,
  },
  {
    uses: pinned("actions/download-artifact"),
    with: {
      pattern: "macos-e2e-summary-shard-*",
      path: "${{ runner.temp }}/macos-e2e-summaries/macos-e2e-summary-shard-1",
      "merge-multiple": false,
    },
  },
  {
    run: 'node scripts/macos-e2e/verify-summary.ts --shards 1 --dir "$RUNNER_TEMP/macos-e2e-summaries"',
  },
];

const PUBLIC_RUN =
  "(github.event_name == 'push' || github.event_name == 'workflow_dispatch')";

function verifySuiteJob(jobs: Fields, pinned: Pinned): void {
  const { steps: _, ...job } = jsonRecord(jobs["macos-e2e"]);
  assert.deepEqual(job, {
    needs: ["changes", "repo-checks"],
    if: `\${{ !cancelled() && github.repository == 'vulcancodehq/foreman-public' && needs.changes.result == 'success' && ${PUBLIC_RUN} }}`,
    "runs-on": "macos-15",
    "timeout-minutes": JOB_LIMIT,
    permissions: { contents: "read" },
  });
  const steps = rows(jsonRecord(jobs["macos-e2e"]), "steps");
  const limits = steps
    .filter(({ run }) => String(run).includes("macos-e2e"))
    .map((step) => Number(step["timeout-minutes"]));
  assert.deepEqual(
    steps.map(joinContinuations),
    suiteSteps(pinned, limits).map(joinContinuations),
  );
  assert.ok(
    limits.reduce((sum, limit) => sum + limit, 0) < JOB_LIMIT,
    "The steps must time out before the job does",
  );
}

function verifySummaryJob(jobs: Fields, pinned: Pinned): void {
  const { steps: _, ...job } = jsonRecord(jobs["macos-e2e-summary"]);
  assert.deepEqual(job, {
    needs: ["changes", "repo-checks", "macos-e2e"],
    if: `\${{ !cancelled() && github.repository == 'vulcancodehq/foreman-public' && ${PUBLIC_RUN} }}`,
    "runs-on": "ubuntu-24.04",
    "timeout-minutes": 5,
    permissions: { contents: "read" },
  });
  assert.deepEqual(
    rows(jsonRecord(jobs["macos-e2e-summary"]), "steps").map(joinContinuations),
    summarySteps(pinned),
  );
}

function verifyGatingJobs(yaml: string, workflows: ReleaseWorkflows): void {
  const jobs = parseJobs(yaml);
  const pinned = pinnedActions(workflows);
  verifySuiteJob(jobs, pinned);
  verifySummaryJob(jobs, pinned);

  const dependents = (needed: string) =>
    Object.entries(jobs)
      .filter(([, job]) => [jsonRecord(job).needs].flat().includes(needed))
      .map(([name]) => name);

  assert.deepEqual(dependents("macos-e2e"), ["macos-e2e-summary", "check"]);
  assert.deepEqual(dependents("macos-e2e-summary"), ["check"]);
}

const SUMMARY_PATH = "$RUNNER_TEMP/foreman-e2e-summary.json";
const PREPARE_STEP = "- name: Prepare offline macOS E2E artifacts\n";
const RUN_STEP = "- name: Run offline macOS E2E suite\n";
const UPSTREAM_STEP = "- name: Require every upstream job to succeed\n";
const VERIFY_STEP = "- run: node scripts/macos-e2e/verify-summary.ts";
const OPT_IN = 'FOREMAN_MACOS_E2E_DISPOSABLE_HOST: "1"\n';
const IGNORED = "continue-on-error: true\n";

type Change = readonly [string | RegExp, string];

const SHARED_CHANGES: readonly Change[] = [
  [/(?<=checkout@)\w+/, "0".repeat(40)],
  ["persist-credentials: false", "persist-credentials: true"],
  ["contents: read", "contents: write"],
  [/(?=    permissions:)/, `    ${IGNORED}`],
  [/(?=    permissions:)/, "    env:\n      TOKEN: ${{ secrets.TOKEN }}\n"],
  ["      - macos-e2e\n", ""],
  ["      - macos-e2e-summary\n", ""],
];

const CHANGES: Readonly<Record<string, readonly Change[]>> = {
  "macos-e2e": [
    ...SHARED_CHANGES,
    [/(?<=action-setup@)\w+/, "0".repeat(40)],
    ["      - run: pnpm install --frozen-lockfile\n", ""],
    ["install --frozen-lockfile", "install"],
    ["$RUNNER_TEMP/foreman-e2e-home", SUMMARY_PATH],
    ["$RUNNER_TEMP/foreman-e2e-artifacts", SUMMARY_PATH],
    [/(?<=run \\\n.*\n.*)\$RUNNER_TEMP\/foreman-e2e-artifacts/, SUMMARY_PATH],
    [SUMMARY_PATH, "$RUNNER_TEMP/foreman-e2e-home/summary.json"],
    ["}}/foreman-e2e-summary.json", "}}/foreman-e2e-home/diagnostics.ndjson"],
    [RUN_STEP, `${RUN_STEP}        if: \${{ false }}\n`],
    [RUN_STEP, `${RUN_STEP}        ${IGNORED}`],
    [PREPARE_STEP, `${PREPARE_STEP}        if: always()\n`],
    [
      "run.ts run \\\n",
      "run.ts run --scenario stock-provision-and-upgrade \\\n",
    ],
    ["run: node", "run: FOREMAN_MACOS_E2E_DISPOSABLE_HOST=1 node"],
    [PREPARE_STEP, `${PREPARE_STEP}        env:\n          ${OPT_IN}`],
    [/(?<=foreman-e2e-summary\.json"\n)/, "          curl example.com\n"],
    [OPT_IN, `${OPT_IN}          GH_TOKEN: \${{ github.token }}\n`],
    [RUN_STEP, `- uses: actions/cache@${"0".repeat(40)}\n      ${RUN_STEP}`],
    ["timeout-minutes: 22", "timeout-minutes: 30"],
    ["        timeout-minutes: 14\n", ""],
    ["if-no-files-found: error", "if-no-files-found: warn"],
    ["- if: always()\n        uses", "- uses"],
  ],
  "macos-e2e-summary": [
    ...SHARED_CHANGES,
    ["!cancelled()", "always()"],
    ["!cancelled()", "success()"],
    ["needs: [changes, repo-checks, macos-e2e]", "needs: [macos-e2e]"],
    ['"repo-checks", "macos-e2e"]', '"repo-checks"]'],
    [UPSTREAM_STEP, `${UPSTREAM_STEP}        ${IGNORED}`],
    [/(?<=download-artifact@)\w+/, "0".repeat(40)],
    ["pattern: macos-e2e-summary-shard-*", "pattern: macos-*"],
    ["summaries/macos-e2e-summary-shard-1", "summaries"],
    ["merge-multiple: false", "merge-multiple: true"],
    ["--shards 1", "--shards 2"],
    [/(?<=-summaries")\n/, " || true\n"],
    [VERIFY_STEP, `- if: \${{ false }}\n        ${VERIFY_STEP.slice(2)}`],
  ],
};

function mutate(yaml: string, job: string, [before, after]: Change): string {
  const start = yaml.indexOf(`  ${job}:\n`);
  assert.ok(start >= 0);
  const rest = yaml.slice(start);
  const changed = rest.replace(before, () => after);
  assert.ok(changed !== rest, `Nothing matches ${String(before)}`);
  const mutated = yaml.slice(0, start) + changed;
  assert.deepEqual(parseDocument(mutated).errors, []);

  return mutated;
}

/** Accepts both macOS jobs in `yaml`, and proves that each unsafe change to one is refused. */
export function assertGatingJobs(
  yaml: string,
  workflows: ReleaseWorkflows,
): void {
  verifyGatingJobs(yaml, workflows);
  for (const [job, changes] of Object.entries(CHANGES))
    for (const change of changes) {
      const mutated = mutate(yaml, job, change);
      assert.throws(
        () => {
          verifyGatingJobs(mutated, workflows);
        },
        { name: "AssertionError" },
        `${job} accepted ${change[1]} in place of ${String(change[0])}`,
      );
    }
}
