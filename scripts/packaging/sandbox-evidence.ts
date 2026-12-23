import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { jsonRecord } from "../distribution/json.ts";
import { strings } from "../impact-map.ts";
import { downloadArtifact } from "../mirror-ci-download.ts";
import { api, systemRuntime, type Mirror } from "../mirror-ci-lib.ts";
import { readZip } from "./artifact-zip.ts";
import { SEMVER_RE, SHA256_RE } from "./homebrew.ts";
import {
  expectFields,
  matching,
  nonNegativeInteger,
  oneOf,
  positiveInteger,
  rows,
  strict,
  type Fields,
} from "./json-fields.ts";
import {
  ARTIFACT_DIGEST_RE,
  parseAssetRows,
  sha,
  TAG_RE,
  UUID_V4_RE,
  type BuildArtifact,
} from "./release-records.ts";
import { decodeUtf8 } from "./reviewed-notices.ts";

const SANDBOX = {
  id: 1504428812,
  full_name: "vulcancodehq/foreman-sandbox",
} as const;
const SANDBOX_WORKFLOW = ".github/workflows/verify-candidate.yml";
const DISPATCHER = { id: 333349492, type: "Bot" } as const;
const ARTIFACT_NAME = "verification-evidence";
const EVIDENCE_FILE = "evidence.json";
const COMPLETION_BUDGET_MS = 60_000;
const COMPLETION_INTERVAL_MS = 5_000;
const JOB_RESULTS = ["success", "failure", "cancelled", "skipped"] as const;
const NON_EMPTY_RE = /./;

export interface SandboxRun {
  sandbox_run_id: number;
  sandbox_run_attempt: 1;
}

const nullable = <T>(
  fields: Fields,
  key: string,
  parse: (fields: Fields, key: string) => T,
): T | null => (fields[key] === null ? null : parse(fields, key));

const boolean = (fields: Fields, key: string) =>
  oneOf(fields, key, [true, false]);

const nonEmpty = (fields: Fields, key: string) =>
  matching(fields, key, NON_EMPTY_RE);

const tag = (fields: Fields, key: string) => matching(fields, key, TAG_RE);

const semver = (fields: Fields, key: string) =>
  matching(fields, key, SEMVER_RE);

const digest = (fields: Fields, key: string) =>
  matching(fields, key, SHA256_RE);

const uuid = (fields: Fields, key: string) => matching(fields, key, UUID_V4_RE);

const runBinding = (fields: Fields) => ({
  sandbox_run_id: positiveInteger(fields, "sandbox_run_id"),
  sandbox_run_attempt: positiveInteger(fields, "sandbox_run_attempt"),
});

const assertionCounts = (fields: Fields) => ({
  assertion_count: nonNegativeInteger(fields, "assertion_count"),
  failed_count: nonNegativeInteger(fields, "failed_count"),
});

const parseActor = (value: unknown) => {
  const actor = jsonRecord(value);

  return { id: positiveInteger(actor, "id"), type: nonEmpty(actor, "type") };
};

const parseTriage = (fields: Fields) => ({
  candidate_release: tag(fields, "candidate_release"),
  previous_release: nullable(fields, "previous_release", tag),
  evaluator_ref: nonEmpty(fields, "evaluator_ref"),
  evaluator_commit_sha: sha(fields, "evaluator_commit_sha"),
  floor_source: nonEmpty(fields, "floor_source"),
  floor_suites: strings(fields.floor_suites, "floor_suites"),
  selected_suites: strings(fields.selected_suites, "selected_suites"),
  unmapped_files: strings(fields.unmapped_files, "unmapped_files"),
  ignored_release_metadata: strings(
    fields.ignored_release_metadata,
    "ignored_release_metadata",
  ),
  override: nonEmpty(fields, "override"),
  skip_e2e: boolean(fields, "skip_e2e"),
  skip_upgrade: boolean(fields, "skip_upgrade"),
  needs_playwright: boolean(fields, "needs_playwright"),
});

function parseExecution(parent: Fields, key: string) {
  const fields = jsonRecord(parent[key]);
  const downloads = jsonRecord(fields.downloaded_assets);

  return {
    run_id: nonEmpty(fields, "run_id"),
    ok: boolean(fields, "ok"),
    manifest_digest: nullable(fields, "manifest_digest", digest),
    request_id: nullable(fields, "request_id", uuid),
    ...runBinding(fields),
    observed_candidate_version: nullable(
      fields,
      "observed_candidate_version",
      semver,
    ),
    observed_previous_version: nullable(
      fields,
      "observed_previous_version",
      semver,
    ),
    downloaded_assets: {
      candidate: parseAssetRows(downloads, "candidate"),
      previous: parseAssetRows(downloads, "previous"),
    },
    suites: rows(fields, "suites").map((suite) => ({
      id: nonEmpty(suite, "id"),
      status: nonEmpty(suite, "status"),
      ...assertionCounts(suite),
    })),
    delegated_acceptance: nullable(
      fields,
      "delegated_acceptance",
      (owner, name) => {
        const acceptance = jsonRecord(owner[name]);

        return {
          ok: boolean(acceptance, "ok"),
          ...assertionCounts(acceptance),
        };
      },
    ),
  };
}

function parseCleanup(parent: Fields, key: string) {
  const fields = jsonRecord(parent[key]);

  return {
    schema_version: oneOf(fields, "schema_version", [1]),
    ok: boolean(fields, "ok"),
    run_tag: nonEmpty(fields, "run_tag"),
    ...runBinding(fields),
  };
}

const parseEvidence = strict((fields) => ({
  schema_version: oneOf(fields, "schema_version", [1]),
  repository: oneOf(fields, "repository", [SANDBOX.full_name]),
  repository_id: oneOf(fields, "repository_id", [SANDBOX.id]),
  workflow: oneOf(fields, "workflow", [SANDBOX_WORKFLOW]),
  ...runBinding(fields),
  sandbox_head_sha: sha(fields, "sandbox_head_sha"),
  run_tag: nonEmpty(fields, "run_tag"),
  event_name: nonEmpty(fields, "event_name"),
  event_action: nullable(fields, "event_action", nonEmpty),
  sender: parseActor(fields.sender),
  actor_id: positiveInteger(fields, "actor_id"),
  triggering_actor_id: positiveInteger(fields, "triggering_actor_id"),
  promote: boolean(fields, "promote"),
  simulate_failure: boolean(fields, "simulate_failure"),
  cancelled: boolean(fields, "cancelled"),
  candidate_release: tag(fields, "candidate_release"),
  previous_release: nullable(fields, "previous_release", tag),
  request_id: nullable(fields, "request_id", uuid),
  manifest_digest: nullable(fields, "manifest_digest", digest),
  triage_result: oneOf(fields, "triage_result", JOB_RESULTS),
  tier3_result: oneOf(fields, "tier3_result", JOB_RESULTS),
  triage: parseTriage(jsonRecord(fields.triage)),
  execution: nullable(fields, "execution", parseExecution),
  cleanup: nullable(fields, "cleanup", parseCleanup),
}));

export type VerificationEvidence = ReturnType<typeof parseEvidence>;

export interface SandboxEvidence {
  evidence: VerificationEvidence;
  artifact: BuildArtifact;
}

/** Takes the sandbox token out of `env`, so no other child process inherits it. */
export function takeSandboxClient(
  env: NodeJS.ProcessEnv,
  runtime = systemRuntime,
): Mirror {
  const { SANDBOX_EVIDENCE_READ_TOKEN: token } = env;
  assert.ok(token, "SANDBOX_EVIDENCE_READ_TOKEN is required");
  delete env.SANDBOX_EVIDENCE_READ_TOKEN;
  const childEnv = { ...env };
  delete childEnv.GH_TOKEN;
  delete childEnv.GITHUB_TOKEN;

  return {
    repo: SANDBOX.full_name,
    token,
    secrets: [token],
    env: childEnv,
    runtime,
  };
}

function listAll(sandbox: Mirror, path: string, key: string): Fields[] {
  const listing = api(sandbox, `${path}?per_page=100`);
  const items = rows(listing, key);
  assert.equal(listing.total_count, items.length, `Incomplete list of ${key}`);

  return items;
}

function onlyNamed(items: Fields[], name: string): Fields {
  const [item, ...others] = items.filter((entry) => entry.name === name);
  assert.ok(item && !others.length, `The sandbox run needs one ${name}`);

  return item;
}

const readRun = (sandbox: Mirror, id: number, timeoutMs?: number) =>
  api(sandbox, `actions/runs/${id}`, timeoutMs);

// The sandbox requests promotion from its last job, so its run may still be finishing.
async function completedRun(sandbox: Mirror, id: number): Promise<Fields> {
  const { now, sleep } = sandbox.runtime;
  const deadline = now() + COMPLETION_BUDGET_MS;
  for (;;) {
    const timeoutMs = Math.floor(deadline - now());
    if (timeoutMs < 1) break;
    const run = readRun(sandbox, id, timeoutMs);
    const remaining = deadline - now();
    if (remaining < 0) break;
    if (run.status === "completed") return run;
    if (Math.floor(remaining) < 1) break;
    await sleep(Math.min(COMPLETION_INTERVAL_MS, remaining));
  }
  throw new Error(
    `Sandbox run ${id} did not complete within ${COMPLETION_BUDGET_MS / 1000} seconds`,
  );
}

function verifyRun(
  run: Fields,
  { sandbox_run_id: id, sandbox_run_attempt }: SandboxRun,
): string {
  const repository = jsonRecord(run.repository);
  const observed = {
    ...run,
    repository: { id: repository.id, full_name: repository.full_name },
    actor: parseActor(run.actor),
    triggering_actor: parseActor(run.triggering_actor),
  };
  expectFields<Fields>(`Sandbox run ${id}`, observed, {
    id,
    repository: SANDBOX,
    path: SANDBOX_WORKFLOW,
    head_branch: "main",
    event: "repository_dispatch",
    run_attempt: sandbox_run_attempt,
    actor: DISPATCHER,
    triggering_actor: DISPATCHER,
    status: "completed",
    conclusion: "success",
  });

  return sha(run, "head_sha");
}

function verifyJobs(
  sandbox: Mirror,
  { sandbox_run_id: id, sandbox_run_attempt: attempt }: SandboxRun,
) {
  const path = `actions/runs/${id}/attempts/${attempt}/jobs`;
  const jobs = listAll(sandbox, path, "jobs");
  for (const { name, status, conclusion } of jobs)
    assert.ok(
      status === "completed" && conclusion !== "cancelled",
      `Sandbox job ${String(name)} was cancelled or did not complete`,
    );
  for (const name of ["triage", "evidence"])
    expectFields(`Sandbox job ${name}`, onlyNamed(jobs, name), {
      conclusion: "success",
    });

  return oneOf(onlyNamed(jobs, "tier-3"), "conclusion", ["success", "skipped"]);
}

function findArtifact(
  sandbox: Mirror,
  id: number,
  head_sha: string,
): BuildArtifact {
  const path = `actions/runs/${id}/artifacts`;
  const artifact = onlyNamed(
    listAll(sandbox, path, "artifacts"),
    ARTIFACT_NAME,
  );
  const run = jsonRecord(artifact.workflow_run);
  assert.equal(artifact.expired, false, `${ARTIFACT_NAME} has expired`);
  expectFields(`The run of ${ARTIFACT_NAME}`, run, { id, head_sha });

  return {
    name: ARTIFACT_NAME,
    id: positiveInteger(artifact, "id"),
    digest: matching(artifact, "digest", ARTIFACT_DIGEST_RE),
  };
}

function readEvidence(
  sandbox: Mirror,
  artifact: BuildArtifact,
): VerificationEvidence {
  const temp = mkdtempSync(join(tmpdir(), "foreman-sandbox-evidence-"));
  try {
    const zip = downloadArtifact(sandbox, artifact, temp);
    const file = readZip(zip, [EVIDENCE_FILE]).get(EVIDENCE_FILE);
    assert.ok(file);

    return parseEvidence(JSON.parse(decodeUtf8(file)));
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

/** Reads the evidence of one sandbox run and binds it to what GitHub reports about that run. */
export async function fetchSandboxEvidence(
  sandbox: Mirror,
  run: SandboxRun,
): Promise<SandboxEvidence> {
  const { sandbox_run_id: id } = run;
  const sandbox_head_sha = verifyRun(await completedRun(sandbox, id), run);
  const tier3_result = verifyJobs(sandbox, run);
  const artifact = findArtifact(sandbox, id, sandbox_head_sha);
  const evidence = readEvidence(sandbox, artifact);
  assert.equal(
    verifyRun(readRun(sandbox, id), run),
    sandbox_head_sha,
    `Sandbox run ${id} changed while its evidence was downloaded`,
  );
  expectFields("Sandbox evidence", evidence, {
    ...run,
    sandbox_head_sha,
    event_name: "repository_dispatch",
    event_action: "verify-candidate",
    sender: DISPATCHER,
    actor_id: DISPATCHER.id,
    triggering_actor_id: DISPATCHER.id,
    triage_result: "success",
    tier3_result,
    cancelled: false,
    simulate_failure: false,
  });

  return { evidence, artifact };
}
