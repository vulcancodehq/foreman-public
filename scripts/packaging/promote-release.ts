import assert from "node:assert/strict";
import { parseArgs } from "node:util";
import type { Mirror } from "../mirror-ci-lib.ts";
import { ROOT, run, type Command } from "../release.ts";
import { evaluateTrustedRange } from "../triage-impact.ts";
import { writeGitHub } from "./github-api.ts";
import {
  latestRelease,
  measureRelease,
  releaseById,
} from "./github-release.ts";
import { DEFAULT_REPO } from "./homebrew.ts";
import {
  expectFields,
  matching,
  oneOf,
  positiveInteger,
  type Fields,
} from "./json-fields.ts";
import {
  approvedBaseline,
  authorizePromotion,
  type TrustedImpact,
} from "./promotion-gate.ts";
import {
  computeManifestDigest,
  promoterFromEnv,
  type PromotionRecord,
  type PromotionRoute,
} from "./promotion-record.ts";
import { assertBaseline } from "./release-baseline.ts";
import {
  TAG_RE,
  UUID_V4_RE,
  type CandidatePublicationRecord,
  type PublisherRun,
  type ReleaseIdentity,
} from "./release-records.ts";
import { releaseStateStore, type ReleaseStateStore } from "./release-state.ts";
import { assertLiveTag, verifySignedTag } from "./release-tag.ts";
import {
  fetchSandboxEvidence,
  takeSandboxClient,
  type SandboxEvidence,
} from "./sandbox-evidence.ts";

const EVALUATOR_INPUTS = [
  "verification/impact-map.yaml",
  "scripts/triage-impact.ts",
  "scripts/impact-map.ts",
  "scripts/packaging/cargo-version.ts",
  "scripts/distribution/json.ts",
];
const DECIMAL_RE = /^[1-9]\d*$/;

export interface PromotionRequest {
  tag: string;
  request_id: string;
  sandbox_run_id: number;
  sandbox_run_attempt: number;
}

export interface PromotionOptions {
  request: PromotionRequest;
  dryRun: boolean;
  promoter: PublisherRun;
  cwd: string;
  cmd: Command;
  sandbox: Mirror;
  store: ReleaseStateStore;
  /** Evaluates a commit range with the impact map on trusted `main`. */
  impact: (base: string, head: string) => TrustedImpact;
  now: () => Date;
}

export interface PromotionResult {
  status: "dry_run" | "promoted";
  tag: string;
  release_id: number;
  route: PromotionRoute;
  request_id: string;
  manifest_digest: string;
}

interface Authorization extends SandboxEvidence {
  identity: ReleaseIdentity;
  candidate: CandidatePublicationRecord;
  manifest_digest: string;
  route: PromotionRoute;
}

function parseRequest(request: PromotionRequest) {
  const fields: Fields = { ...request };
  matching(fields, "request_id", UUID_V4_RE);

  return {
    tag: matching(fields, "tag", TAG_RE),
    sandboxRun: {
      sandbox_run_id: positiveInteger(fields, "sandbox_run_id"),
      sandbox_run_attempt: oneOf(fields, "sandbox_run_attempt", [1]),
    },
  };
}

function heldCandidate(
  { request, store, now }: PromotionOptions,
  identity: ReleaseIdentity,
): CandidatePublicationRecord {
  const { tag, request_id } = request;
  const { candidate, promotion } = store.readRequest(tag, request_id);
  assert.equal(promotion, null, `Request ${request_id} was already used`);
  assert.ok(candidate, `${tag} has no candidate record`);
  expectFields(`The candidate record of ${tag}`, candidate, {
    ...identity,
    status: "held_prerelease",
    immutable: true,
    request_id,
  });
  assert.ok(
    now().getTime() < Date.parse(candidate.expires_at),
    `Request ${request_id} expired at ${candidate.expires_at}`,
  );

  return candidate;
}

function assertTrustedEvaluator(
  { cwd, cmd }: PromotionOptions,
  evaluator: string,
): void {
  const main = cmd("git", ["rev-list", "--first-parent", "HEAD"], cwd);
  assert.ok(
    main.split("\n").includes(evaluator),
    `The sandbox evaluator ${evaluator} is not a commit of main`,
  );
  const range = ["diff", "--name-only", evaluator, "HEAD"];
  assert.equal(
    cmd("git", [...range, "--", ...EVALUATOR_INPUTS], cwd).trim(),
    "",
    "The impact evaluator changed on main after the sandbox used it",
  );
}

async function authorize(options: PromotionOptions): Promise<Authorization> {
  const { cwd, cmd, sandbox, impact } = options;
  const { tag, sandboxRun } = parseRequest(options.request);
  const identity = verifySignedTag(cwd, tag, cmd);
  assertLiveTag(cmd, tag, identity);
  const candidate = heldCandidate(options, identity);
  const { peeled_commit_sha: baseline } = approvedBaseline(candidate);
  const manifest_digest = computeManifestDigest(candidate);
  const source = await fetchSandboxEvidence(sandbox, sandboxRun);
  assertTrustedEvaluator(options, source.evidence.triage.evaluator_commit_sha);
  const route = authorizePromotion(source.evidence, {
    candidate,
    manifest_digest,
    trusted: impact(baseline, candidate.release_commit_sha),
  });

  return { ...source, identity, candidate, manifest_digest, route };
}

function recheck(
  options: PromotionOptions,
  { identity, candidate }: Authorization,
): void {
  const { cmd } = options;
  const { tag } = candidate;
  assertBaseline(cmd, tag, candidate.baseline_transition);
  const live = releaseById(cmd, candidate.release_id);
  expectFields(`Release ${tag}`, live, {
    tag,
    draft: false,
    prerelease: true,
    immutable: true,
  });
  assert.deepEqual(
    measureRelease(cmd, live),
    candidate.assets,
    `Release assets on ${tag} differ from its candidate record`,
  );
  assertLiveTag(cmd, tag, identity);
  assert.deepEqual(
    heldCandidate(options, identity),
    candidate,
    `The candidate record of ${tag} changed during verification`,
  );
}

function moveLatest(
  cmd: Command,
  { tag, release_id }: CandidatePublicationRecord,
): void {
  writeGitHub(cmd, ["PATCH", `releases/${release_id}`], {
    prerelease: false,
    make_latest: "true",
  });
  const latest = latestRelease(cmd);
  assert.ok(latest, "GitHub reports no latest release");
  expectFields("The latest release", latest, {
    id: release_id,
    tag,
    draft: false,
    prerelease: false,
  });
}

function promotionReceipt(
  { promoter, now }: PromotionOptions,
  { evidence, artifact, candidate, manifest_digest, route }: Authorization,
): PromotionRecord {
  return {
    schema_version: 1,
    kind: "promotion_record",
    repository: DEFAULT_REPO,
    tag: candidate.tag,
    version: candidate.version,
    request_id: candidate.request_id,
    release_id: candidate.release_id,
    manifest_digest,
    route,
    sandbox_run_id: evidence.sandbox_run_id,
    sandbox_run_attempt: 1,
    sandbox_artifact_id: artifact.id,
    sandbox_artifact_digest: artifact.digest,
    promoted_at: now().toISOString(),
    promoter,
  };
}

function promote(options: PromotionOptions, authorized: Authorization): void {
  const { cmd, store } = options;
  const { candidate } = authorized;
  const { tag, request_id } = candidate;
  try {
    moveLatest(cmd, candidate);
    store.recordPromotion(tag, request_id, (live) => {
      assert.deepEqual(live, candidate, "The candidate record changed");

      return promotionReceipt(options, authorized);
    });
  } catch (error) {
    throw new Error(
      `${tag} may already be the latest release, but request ${request_id} has no promotion record: ${error instanceof Error ? error.message : String(error)}`,
      { cause: error },
    );
  }
}

export async function promoteRelease(
  options: PromotionOptions,
): Promise<PromotionResult> {
  const authorized = await authorize(options);
  const { candidate, route, manifest_digest } = authorized;
  const { tag, release_id, request_id } = candidate;
  recheck(options, authorized);
  if (!options.dryRun) promote(options, authorized);

  return {
    status: options.dryRun ? "dry_run" : "promoted",
    tag,
    release_id,
    route,
    request_id,
    manifest_digest,
  };
}

async function main(args: string[], env: NodeJS.ProcessEnv): Promise<void> {
  const sandbox = takeSandboxClient(env);
  const { values } = parseArgs({
    args,
    options: {
      tag: { type: "string", default: "" },
      "request-id": { type: "string", default: "" },
      "sandbox-run-id": { type: "string", default: "" },
      "sandbox-run-attempt": { type: "string", default: "" },
      "dry-run": { type: "boolean", default: false },
    },
  });
  const result = await promoteRelease({
    request: {
      tag: values.tag,
      request_id: values["request-id"],
      sandbox_run_id: Number(matching(values, "sandbox-run-id", DECIMAL_RE)),
      sandbox_run_attempt: Number(
        matching(values, "sandbox-run-attempt", DECIMAL_RE),
      ),
    },
    dryRun: values["dry-run"],
    promoter: promoterFromEnv(env),
    cwd: ROOT,
    cmd: run,
    sandbox,
    store: releaseStateStore(run),
    impact: evaluateTrustedRange,
    now: () => new Date(),
  });
  console.log(JSON.stringify(result));
}

if (import.meta.main) {
  try {
    await main(process.argv.slice(2), process.env);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
