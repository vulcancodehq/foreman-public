import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import type { Release } from "./github-release.ts";
import {
  parseBuildProvenance,
  releaseAssetNames,
  type BuildProvenance,
  type CandidatePublisher,
  type DraftIntentRecord,
  type ReleaseAssetRecord,
  type ReleaseIdentity,
} from "./release-records.ts";
import type { TagState } from "./release-state.ts";

export function buildProvenance(
  { workflow, run_id, run_attempt }: CandidatePublisher,
  path: string | undefined,
  localFallback: boolean,
): BuildProvenance {
  assert.ok(
    (path !== undefined) !== localFallback,
    "Expected exactly one of --provenance and --local-fallback",
  );
  if (path === undefined)
    return { mode: "local_fallback", workflow, run_id, run_attempt };
  const provenance = parseBuildProvenance(
    JSON.parse(readFileSync(path, "utf8")),
  );
  assert.equal(
    provenance.mode,
    "mirror",
    "--provenance requires a mirror build",
  );

  return provenance;
}

export type TrustedDraft = Exclude<
  DraftIntentRecord,
  { status: "draft_pending" }
>;
export type PendingDraft = Extract<
  DraftIntentRecord,
  { status: "publish_pending" }
>;

/** Accepts only a draft record written for this signed tag and release after verification. */
export function trustedDraft(
  [tag, identity]: readonly [string, ReleaseIdentity],
  { draft, candidate }: TagState,
  release: Release,
): TrustedDraft {
  assert.equal(candidate, null, `${tag} already has a candidate record`);
  assert.ok(
    draft && draft.status !== "draft_pending",
    `${tag} has no verified draft record`,
  );
  assert.partialDeepStrictEqual(
    draft,
    { ...identity, release_id: release.id },
    `The draft record of ${tag} describes another release`,
  );

  return draft;
}

export function assertDistribution(
  { tag, distribution_assets }: TrustedDraft,
  assets: ReleaseAssetRecord[],
): void {
  const { native } = releaseAssetNames(tag.slice(1));
  assert.deepEqual(
    assets.filter(({ name }) => !native.includes(name)),
    distribution_assets,
    `The distribution of ${tag} differs from its draft record`,
  );
}

export function assertDraftUnchanged(
  live: TagState,
  draft: TrustedDraft,
): void {
  assert.deepEqual(
    live,
    { draft, candidate: null },
    `The draft record of ${draft.tag} changed during publication`,
  );
}
