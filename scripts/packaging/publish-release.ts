import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { appendFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { REPOSITORY, ROOT, run, type Command } from "../release.ts";
import {
  downloadAssets,
  findRelease,
  matchAssets,
  measureAsset,
  measureRelease,
  releaseById,
  type AssetBytes,
  type Release,
} from "./github-release.ts";
import { assertBaseline, resolveBaseline } from "./release-baseline.ts";
import {
  assertDistribution,
  assertDraftUnchanged,
  buildProvenance,
  trustedDraft,
  type PendingDraft,
} from "./release-evidence.ts";
import {
  assertProvenanceTree,
  publisherFromEnv,
  recordHeader,
  releaseAssetNames,
  UUID_V4_RE,
  type BuildProvenance,
  type CandidatePublicationRecord,
  type CandidatePublisher,
  type ReleaseAssetRecord,
  type ReleaseIdentity,
} from "./release-records.ts";

export { buildProvenance };
import {
  releaseStateStore,
  type ReleaseStateStore,
  type TagState,
} from "./release-state.ts";
import { assertLiveTag, verifySignedTag } from "./release-tag.ts";
import { sha256 } from "./reviewed-notices.ts";

const AUTHORIZATION_MS = 48 * 60 * 60 * 1000;

export type PublicationSource =
  | { mode: "build"; dir: string; provenance: BuildProvenance }
  | { mode: "reauthorize"; expectedRequestId?: string | undefined };

export interface PublicationOptions {
  tag: string;
  source: PublicationSource;
  publisher: CandidatePublisher;
  promotionGate: string | undefined;
  cwd: string;
  cmd: Command;
  store: ReleaseStateStore;
  now: () => Date;
  uuid: () => string;
}

export interface PublicationResult {
  promotion_gate_bypassed: boolean;
  viewer_sync_needed: boolean;
  request_id: string;
  release_id: number;
  published_immutable: boolean;
  already_promoted: boolean;
}

interface Publication extends PublicationOptions {
  identity: ReleaseIdentity;
  bypassed: boolean;
}

interface LocalBuild {
  dir: string;
  provenance: BuildProvenance;
  native: ReadonlyMap<string, AssetBytes>;
}

type Published = readonly [Release, ReleaseAssetRecord[]];

function measureDistribution(
  cmd: Command,
  tag: string,
): Map<string, AssetBytes> {
  const { distribution } = releaseAssetNames(tag.slice(1));
  const [archive = "", checksum = ""] = distribution;
  const measured = downloadAssets(cmd, tag, distribution);
  assert.equal(
    measured.get(checksum)?.sha256,
    sha256(`${measured.get(archive)?.sha256}  ${archive}\n`),
    `Invalid checksum for ${archive}`,
  );

  return measured;
}

function verifyBuild(
  { cmd, tag }: Publication,
  { native }: LocalBuild,
  release: Release,
): ReleaseAssetRecord[] {
  const assets = measureRelease(cmd, release);
  const local = new Map([...measureDistribution(cmd, tag), ...native]);
  for (const asset of assets)
    assert.deepEqual(
      { size: asset.size, sha256: asset.sha256 },
      local.get(asset.name),
      `Release asset ${asset.name} on ${tag} differs from the expected bytes`,
    );

  return assets;
}

function candidateRecord(
  { tag, identity, publisher, now, uuid }: Publication,
  release: Release,
  { bypassed, assets, baseline_transition, build_provenance }: PendingDraft,
): CandidatePublicationRecord {
  assert.ok(release.published_at, `Release ${tag} has no publication time`);

  return {
    ...recordHeader(tag, identity),
    kind: "candidate_publication",
    request_id: uuid(),
    published_at: new Date(release.published_at).toISOString(),
    expires_at: expiry(now()),
    status: bypassed ? "bypassed_latest" : "held_prerelease",
    release_id: release.id,
    immutable: release.immutable,
    publisher,
    assets,
    baseline_transition,
    build_provenance,
  };
}

const expiry = (from: Date) =>
  new Date(from.getTime() + AUTHORIZATION_MS).toISOString();

function publicationResult(
  { bypassed }: Publication,
  { request_id, release_id, immutable, status }: CandidatePublicationRecord,
  { promoted = false, created = false } = {},
): PublicationResult {
  return {
    promotion_gate_bypassed: bypassed || promoted,
    viewer_sync_needed: created && status === "bypassed_latest",
    request_id,
    release_id,
    published_immutable: immutable,
    already_promoted: promoted,
  };
}

function prepareDraft(
  publication: Publication,
  build: LocalBuild,
  release: Release,
): PendingDraft {
  const { tag, cmd, identity, bypassed, store, now } = publication;
  const draft = trustedDraft([tag, identity], store.read(tag), release);
  const files = [...build.native.keys()].map((name) => join(build.dir, name));
  const repo = ["--repo", REPOSITORY];
  cmd("gh", ["release", "upload", tag, ...files, ...repo, "--clobber"]);
  const uploaded = findRelease(cmd, tag);
  assert.ok(
    uploaded?.draft && uploaded.id === release.id,
    `Release ${tag} stopped being the same draft during upload`,
  );
  const assets = verifyBuild(publication, build, uploaded);
  assertDistribution(draft, assets);
  const pending: PendingDraft = {
    ...draft,
    status: "publish_pending",
    updated_at: now().toISOString(),
    bypassed,
    assets,
    baseline_transition: resolveBaseline(cmd, tag),
    build_provenance: build.provenance,
  };
  store.update(tag, (live) => {
    assertDraftUnchanged(live, draft);

    return { draft: pending, candidate: null };
  });

  return pending;
}

function publishDraft(
  publication: Publication,
  build: LocalBuild,
  draft: Release,
): PublicationResult {
  const { tag, cmd, identity, bypassed, store } = publication;
  const pending = prepareDraft(publication, build, draft);
  const { assets } = pending;
  const flags = bypassed ? ["--latest"] : ["--prerelease", "--latest=false"];
  const edit = ["release", "edit", tag, "--repo", REPOSITORY, "--draft=false"];
  assertLiveTag(cmd, tag, identity);
  cmd("gh", [...edit, ...flags]);
  const published = releaseById(cmd, draft.id);
  assert.ok(
    !published.draft &&
      published.tag === tag &&
      published.prerelease === !bypassed,
    `Release ${tag} was not published as requested`,
  );
  assert.deepEqual(
    matchAssets(published, new Map(assets.map((asset) => [asset.name, asset]))),
    assets,
    `Release assets on ${tag} changed during publication`,
  );
  const candidate = candidateRecord(publication, published, pending);
  store.update(tag, (live) => {
    assertDraftUnchanged(live, pending);

    return { draft: null, candidate };
  });

  return publicationResult(publication, candidate, { created: true });
}

function recoverCandidate(
  publication: Publication,
  [release, assets]: Published,
  live: TagState,
): CandidatePublicationRecord {
  const { tag, cmd, identity } = publication;
  const draft = trustedDraft([tag, identity], live, release);
  assert.ok(
    draft.status === "publish_pending",
    `${tag} was published without recorded evidence`,
  );
  assert.ok(
    !(draft.bypassed && release.prerelease),
    `Release ${tag} is not published as its draft record requested`,
  );
  assertDistribution(draft, assets);
  assert.deepEqual(
    assets,
    draft.assets,
    `Release assets on ${tag} differ from its draft record`,
  );
  assertBaseline(cmd, tag, draft.baseline_transition);

  return candidateRecord(publication, release, draft);
}

function renewCandidate(
  { tag, cmd, identity, bypassed, now, uuid }: Publication,
  [release, assets]: Published,
  recorded: CandidatePublicationRecord,
): CandidatePublicationRecord {
  assert.partialDeepStrictEqual(
    recorded,
    {
      ...identity,
      release_id: release.id,
      immutable: release.immutable,
      assets,
    },
    `Published release ${tag} differs from its candidate record`,
  );
  if (bypassed || !release.prerelease) return recorded;
  assert.equal(recorded.status, "held_prerelease", `${tag} was never held`);
  assertBaseline(cmd, tag, recorded.baseline_transition);

  return { ...recorded, request_id: uuid(), expires_at: expiry(now()) };
}

function reconcilePublished(
  publication: Publication,
  build: LocalBuild,
  release: Release,
): PublicationResult {
  const { tag, cmd, identity, store } = publication;
  let assets: ReleaseAssetRecord[];
  try {
    assets = verifyBuild(publication, build, release);
  } catch (error) {
    if (!(error instanceof assert.AssertionError)) throw error;
    throw new Error(
      `${tag} is already published and cannot be repaired; release a new version: ${error.message}`,
      { cause: error },
    );
  }
  assertLiveTag(cmd, tag, identity);

  const published = [release, assets] as const;
  const state = { created: false, promoted: !release.prerelease };
  const { candidate } = store.update(tag, (live) => {
    state.created = !live.candidate;

    return {
      draft: null,
      candidate: live.candidate
        ? renewCandidate(publication, published, live.candidate)
        : recoverCandidate(publication, published, live),
    };
  });
  assert.ok(candidate);

  return publicationResult(publication, candidate, state);
}

function reauthorize(
  publication: Publication,
  release: Release,
  expectedRequestId?: string,
): PublicationResult {
  const { tag, cmd, identity, store } = publication;
  assert.equal(release.draft, false, `${tag} is still a draft`);
  assertLiveTag(cmd, tag, identity);
  const assets = measureRelease(cmd, release);
  const { candidate } = store.update(tag, (live) => {
    assert.ok(live.candidate, `${tag} has no candidate record`);
    if (expectedRequestId !== undefined)
      assert.equal(
        live.candidate.request_id,
        expectedRequestId,
        `${tag} request ID changed from ${expectedRequestId} to ${live.candidate.request_id}`,
      );
    const next = renewCandidate(publication, [release, assets], live.candidate);

    return { ...live, candidate: next };
  });
  assert.ok(candidate);
  const promoted = !release.prerelease;

  return publicationResult(publication, candidate, { promoted });
}

export function publishRelease(options: PublicationOptions): PublicationResult {
  const { tag, cwd, cmd, source, promotionGate } = options;
  const identity = verifySignedTag(cwd, tag, cmd);
  const publication = {
    ...options,
    identity,
    bypassed: promotionGate === "false",
  };
  const release = findRelease(cmd, tag);
  assert.ok(release, `No GitHub release exists for ${tag}`);
  if (source.mode === "reauthorize")
    return reauthorize(publication, release, source.expectedRequestId);
  const { dir, provenance } = source;
  assertProvenanceTree(provenance, identity.tree_sha);
  const { native } = releaseAssetNames(tag.slice(1));
  const build = {
    dir,
    provenance,
    native: new Map(
      native.map((name) => [name, measureAsset(join(dir, name))]),
    ),
  };

  return release.draft
    ? publishDraft(publication, build, release)
    : reconcilePublished(publication, build, release);
}

const cliOptions = {
  tag: { type: "string" },
  dir: { type: "string" },
  provenance: { type: "string" },
  "local-fallback": { type: "boolean", default: false },
  reauthorize: { type: "boolean", default: false },
  "expected-request-id": { type: "string" },
} as const;

function publicationSource(
  values: ReturnType<
    typeof parseArgs<{ options: typeof cliOptions }>
  >["values"],
  publisher: CandidatePublisher,
): PublicationSource {
  const { dir, provenance, "local-fallback": localFallback } = values;
  const expectedRequestId = values["expected-request-id"];
  if (values.reauthorize) {
    const noBuild = !dir && !provenance && !localFallback;
    assert.ok(noBuild, "--reauthorize accepts no build");
    if (expectedRequestId !== undefined)
      assert.match(
        expectedRequestId,
        UUID_V4_RE,
        "Invalid --expected-request-id",
      );

    return { mode: "reauthorize", expectedRequestId };
  }
  assert.ok(
    expectedRequestId === undefined,
    "--expected-request-id requires --reauthorize",
  );
  assert.ok(dir, "Expected --dir");

  return {
    mode: "build",
    dir: resolve(dir),
    provenance: buildProvenance(publisher, provenance, localFallback),
  };
}

function main(args: string[], env: NodeJS.ProcessEnv): void {
  const { values } = parseArgs({ args, options: cliOptions });
  assert.ok(values.tag, "Expected --tag");
  assert.equal(env.GITHUB_ACTIONS, "true", "Publication runs only in CI");
  assert.equal(env.GITHUB_REPOSITORY, REPOSITORY);
  assert.ok(env.GITHUB_OUTPUT, "GITHUB_OUTPUT is required");
  const publisher = publisherFromEnv(env);
  const result = publishRelease({
    tag: values.tag,
    source: publicationSource(values, publisher),
    publisher,
    promotionGate: env.RELEASE_PROMOTION_GATE,
    cwd: ROOT,
    cmd: run,
    store: releaseStateStore(run),
    now: () => new Date(),
    uuid: randomUUID,
  });
  const lines = Object.entries(result).map(([k, v]) => `${k}=${v}\n`);
  appendFileSync(env.GITHUB_OUTPUT, lines.join(""));
}

if (import.meta.main) {
  try {
    main(process.argv.slice(2), process.env);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
