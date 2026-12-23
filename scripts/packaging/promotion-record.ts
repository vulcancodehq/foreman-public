import { DEFAULT_REPO, SEMVER_RE, SHA256_RE } from "./homebrew.ts";
import { jsonRecord } from "../distribution/json.ts";
import { matching, oneOf, positiveInteger, strict } from "./json-fields.ts";
import {
  ARTIFACT_DIGEST_RE,
  parseWorkflowRun,
  timestamp,
  UUID_V4_RE,
  workflowRunFields,
  type BaselineTransition,
  type CandidatePublicationRecord,
  type PublisherRun,
  type ReleaseAssetRecord,
} from "./release-records.ts";
import { sha256 } from "./reviewed-notices.ts";

const PROMOTE_WORKFLOW_RE = /^\.github\/workflows\/promote-release\.yml$/;
const PROMOTION_ROUTES = ["exemption", "live_run"] as const;

export type PromotionRoute = (typeof PROMOTION_ROUTES)[number];

export interface PromotionRecord {
  schema_version: 1;
  kind: "promotion_record";
  repository: typeof DEFAULT_REPO;
  tag: string;
  version: string;
  request_id: string;
  release_id: number;
  manifest_digest: string;
  route: PromotionRoute;
  sandbox_run_id: number;
  sandbox_run_attempt: 1;
  sandbox_artifact_id: number;
  sandbox_artifact_digest: string;
  promoted_at: string;
  promoter: PublisherRun;
}

export const promoterFromEnv = (env: NodeJS.ProcessEnv): PublisherRun =>
  parseWorkflowRun(workflowRunFields(env), PROMOTE_WORKFLOW_RE);

export const parsePromotionRecord = strict<PromotionRecord>((fields) => {
  const version = matching(fields, "version", SEMVER_RE);

  return {
    schema_version: oneOf(fields, "schema_version", [1]),
    kind: oneOf(fields, "kind", ["promotion_record"]),
    repository: oneOf(fields, "repository", [DEFAULT_REPO]),
    tag: oneOf(fields, "tag", [`v${version}`]),
    version,
    request_id: matching(fields, "request_id", UUID_V4_RE),
    release_id: positiveInteger(fields, "release_id"),
    manifest_digest: matching(fields, "manifest_digest", SHA256_RE),
    route: oneOf(fields, "route", PROMOTION_ROUTES),
    sandbox_run_id: positiveInteger(fields, "sandbox_run_id"),
    sandbox_run_attempt: oneOf(fields, "sandbox_run_attempt", [1]),
    sandbox_artifact_id: positiveInteger(fields, "sandbox_artifact_id"),
    sandbox_artifact_digest: matching(
      fields,
      "sandbox_artifact_digest",
      ARTIFACT_DIGEST_RE,
    ),
    promoted_at: timestamp(fields, "promoted_at"),
    promoter: parseWorkflowRun(
      jsonRecord(fields.promoter),
      PROMOTE_WORKFLOW_RE,
    ),
  };
});

const canonicalAssets = (assets: readonly ReleaseAssetRecord[]) =>
  assets
    .map(({ name, id, size, sha256 }) => ({ name, id, size, sha256 }))
    .sort((a, b) => Number(a.name > b.name) - Number(a.name < b.name));

const canonicalBaseline = (baseline: BaselineTransition) => ({
  mode: baseline.mode,
  tag: baseline.tag,
  release_id: baseline.release_id,
  immutable: baseline.immutable,
  peeled_commit_sha: baseline.peeled_commit_sha,
  assets: canonicalAssets(baseline.assets),
});

/** The sandbox hashes the same JSON, so the key order here is part of the contract. */
export function computeManifestDigest(
  candidate: CandidatePublicationRecord,
): string {
  return sha256(
    JSON.stringify({
      schema_version: 1,
      repository: DEFAULT_REPO,
      tag: candidate.tag,
      version: candidate.version,
      request_id: candidate.request_id,
      release_id: candidate.release_id,
      immutable: candidate.immutable,
      checked_parent_sha: candidate.checked_parent_sha,
      release_commit_sha: candidate.release_commit_sha,
      tag_object_sha: candidate.tag_object_sha,
      tree_sha: candidate.tree_sha,
      assets: canonicalAssets(candidate.assets),
      baseline_transition: canonicalBaseline(candidate.baseline_transition),
    }),
  );
}
