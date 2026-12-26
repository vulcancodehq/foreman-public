import assert from "node:assert/strict";
import { jsonRecord } from "../distribution/json.ts";
import { GIT_SHA_RE } from "./github-api.ts";
import {
  DEFAULT_REPO,
  RELEASE_TARGETS,
  SEMVER_RE,
  SHA256_RE,
} from "./homebrew.ts";
import {
  matching,
  oneOf,
  positiveInteger,
  rows,
  strict,
  type Fields,
} from "./json-fields.ts";

const REPO_RE = /^[A-Za-z0-9][\w.-]*\/[A-Za-z0-9][\w.-]*$/;
export const TAG_RE = /^v\d+\.\d+\.\d+$/;
const WORKFLOW_RE =
  /^\.github\/workflows\/(?:ci|release|release-binaries)\.yml$/;
export const UUID_V4_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
export const ARTIFACT_DIGEST_RE = /^sha256:[0-9a-f]{64}$/;
const ISO_TIME_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/;
const MAIN_REF = "refs/heads/main";
const RELEASE_EVENTS = ["push", "workflow_dispatch"] as const;

export const MIRROR_BUILD_PATH = ".github/workflows/build-binaries.yml";

export interface ReleaseIdentity {
  checked_parent_sha: string;
  release_commit_sha: string;
  tag_object_sha: string;
  tree_sha: string;
}

export interface ReleaseAssetRecord {
  name: string;
  id: number;
  size: number;
  sha256: string;
}

export interface PublisherRun {
  workflow: string;
  run_id: number;
  run_attempt: number;
  ref: typeof MAIN_REF;
  sha: string;
}

export interface CandidatePublisher extends PublisherRun {
  event: (typeof RELEASE_EVENTS)[number];
}

interface RecordHeader extends ReleaseIdentity {
  schema_version: 1;
  repository: typeof DEFAULT_REPO;
  tag: string;
  version: string;
}

export type DraftProgress =
  | {
      status: "draft_pending";
      release_id: number | null;
      distribution_assets: never[];
    }
  | {
      status: "draft_ready";
      release_id: number;
      distribution_assets: ReleaseAssetRecord[];
    }
  | ({
      status: "publish_pending";
      release_id: number;
      distribution_assets: ReleaseAssetRecord[];
    } & PublicationEvidence);

/** What was verified immediately before the release was published. */
export interface PublicationEvidence {
  bypassed: boolean;
  assets: ReleaseAssetRecord[];
  baseline_transition: BaselineTransition;
  build_provenance: BuildProvenance;
}

export type DraftIntentRecord = RecordHeader & {
  kind: "draft_intent";
  created_at: string;
  updated_at: string;
  publisher: PublisherRun;
} & DraftProgress;

export interface BuildArtifact {
  name: string;
  id: number;
  digest: string;
}

export type BuildProvenance =
  | {
      mode: "mirror";
      mirror_repo: string;
      mirror_workflow: typeof MIRROR_BUILD_PATH;
      mirror_run_id: number;
      mirror_run_attempt: 1;
      mirror_event: (typeof RELEASE_EVENTS)[number];
      mirror_tag_sha: string;
      /** Absent from records of builds that ran on the tag itself. */
      mirror_run_head_sha?: string;
      mirror_tree_sha: string;
      artifacts: BuildArtifact[];
    }
  | {
      mode: "local_fallback";
      workflow: string;
      run_id: number;
      run_attempt: number;
    };

interface BaselineRelease {
  tag: string;
  release_id: number;
  peeled_commit_sha: string;
  assets: ReleaseAssetRecord[];
}

export type BaselineTransition =
  | {
      mode: "none";
      tag: null;
      release_id: null;
      immutable: null;
      peeled_commit_sha: null;
      assets: never[];
    }
  | ({ mode: "immutable"; immutable: true } & BaselineRelease)
  | ({ mode: "last_mutable_baseline"; immutable: false } & BaselineRelease);

export interface CandidatePublicationRecord extends RecordHeader {
  kind: "candidate_publication";
  request_id: string;
  published_at: string;
  expires_at: string;
  status: "held_prerelease" | "bypassed_latest" | "promoted";
  release_id: number;
  immutable: boolean;
  publisher: CandidatePublisher;
  build_provenance: BuildProvenance;
  baseline_transition: BaselineTransition;
  assets: ReleaseAssetRecord[];
}

export function releaseAssetNames(version: string) {
  const archives = (name: string) => [name, `${name}.sha256`];

  return {
    native: [
      ...RELEASE_TARGETS.flatMap((target) =>
        archives(`foreman-${version}-${target}.tar.gz`),
      ),
      "SHA256SUMS",
      "foreman.rb",
    ],
    distribution: [
      ...archives(`foreman-distribution-${version}.tar.gz`),
      "release.json",
    ],
  };
}

export function recordHeader(
  tag: string,
  identity: ReleaseIdentity,
): RecordHeader {
  return {
    schema_version: 1,
    repository: DEFAULT_REPO,
    tag,
    version: tag.slice(1),
    ...identity,
  };
}

export const sha = (fields: Fields, key: string) =>
  matching(fields, key, GIT_SHA_RE);

export function timestamp(fields: Fields, key: string): string {
  const value = matching(fields, key, ISO_TIME_RE);
  assert.equal(
    new Date(Date.parse(value) || 0).toISOString(),
    value,
    `Invalid ${key}`,
  );

  return value;
}

function parseHeader(fields: Fields): RecordHeader {
  const version = matching(fields, "version", SEMVER_RE);

  return {
    schema_version: oneOf(fields, "schema_version", [1]),
    repository: oneOf(fields, "repository", [DEFAULT_REPO]),
    tag: oneOf(fields, "tag", [`v${version}`]),
    version,
    checked_parent_sha: sha(fields, "checked_parent_sha"),
    release_commit_sha: sha(fields, "release_commit_sha"),
    tag_object_sha: sha(fields, "tag_object_sha"),
    tree_sha: sha(fields, "tree_sha"),
  };
}

export const parseAssetRows = (
  fields: Fields,
  key: string,
): ReleaseAssetRecord[] =>
  rows(fields, key).map((asset) => ({
    name: matching(asset, "name", /^[\w.-]+$/),
    id: positiveInteger(asset, "id"),
    size: positiveInteger(asset, "size"),
    sha256: matching(asset, "sha256", SHA256_RE),
  }));

function parseAssets(
  fields: Fields,
  key: string,
  expected: readonly string[],
): ReleaseAssetRecord[] {
  const assets = parseAssetRows(fields, key);
  assert.deepEqual(
    assets.map(({ name }) => name),
    [...expected].sort(),
    `Invalid ${key} inventory`,
  );

  return assets;
}

export function parseWorkflowRun(
  fields: Fields,
  workflow: RegExp,
): PublisherRun {
  return {
    workflow: matching(fields, "workflow", workflow),
    run_id: positiveInteger(fields, "run_id"),
    run_attempt: positiveInteger(fields, "run_attempt"),
    ref: oneOf(fields, "ref", [MAIN_REF]),
    sha: sha(fields, "sha"),
  };
}

const parsePublisher = (fields: Fields) =>
  parseWorkflowRun(fields, WORKFLOW_RE);

function parseCandidatePublisher(fields: Fields): CandidatePublisher {
  return {
    ...parsePublisher(fields),
    event: oneOf(fields, "event", RELEASE_EVENTS),
  };
}

/** Identifies a workflow run on main by workflow path, not display name. */
export function workflowRunFields(env: NodeJS.ProcessEnv): Fields {
  const { GITHUB_WORKFLOW_REF: workflowRef = "" } = env;
  const prefix = `${DEFAULT_REPO}/`;
  const suffix = `@${MAIN_REF}`;
  assert.ok(
    workflowRef.startsWith(prefix) && workflowRef.endsWith(suffix),
    `Expected a ${DEFAULT_REPO} workflow on ${MAIN_REF}`,
  );

  return {
    workflow: workflowRef.slice(prefix.length, -suffix.length),
    run_id: Number(env.GITHUB_RUN_ID),
    run_attempt: Number(env.GITHUB_RUN_ATTEMPT),
    ref: env.GITHUB_REF,
    sha: env.GITHUB_SHA,
    event: env.GITHUB_EVENT_NAME,
  };
}

export const publisherFromEnv = (env: NodeJS.ProcessEnv): CandidatePublisher =>
  parseCandidatePublisher(workflowRunFields(env));

function parseDraftProgress(fields: Fields, version: string): DraftProgress {
  const status = oneOf(fields, "status", [
    "draft_pending",
    "draft_ready",
    "publish_pending",
  ]);
  if (status === "draft_pending")
    return {
      status,
      release_id:
        fields.release_id === null
          ? null
          : positiveInteger(fields, "release_id"),
      distribution_assets: [],
    };
  const { native, distribution } = releaseAssetNames(version);
  const ready = {
    release_id: positiveInteger(fields, "release_id"),
    distribution_assets: parseAssets(
      fields,
      "distribution_assets",
      distribution,
    ),
  };
  if (status === "draft_ready") return { status, ...ready };

  return {
    status,
    ...ready,
    bypassed: oneOf(fields, "bypassed", [true, false]),
    assets: parseAssets(fields, "assets", [...native, ...distribution]),
    baseline_transition: parseBaseline(jsonRecord(fields.baseline_transition)),
    build_provenance: parseProvenanceFields(
      jsonRecord(fields.build_provenance),
    ),
  };
}

function parseProvenanceFields(fields: Fields): BuildProvenance {
  const mode = oneOf(fields, "mode", ["mirror", "local_fallback"]);
  if (mode === "local_fallback")
    return {
      mode,
      workflow: matching(fields, "workflow", WORKFLOW_RE),
      run_id: positiveInteger(fields, "run_id"),
      run_attempt: positiveInteger(fields, "run_attempt"),
    };
  const artifacts = rows(fields, "artifacts").map((artifact) => ({
    name: matching(artifact, "name", /^native-[\w-]+$/),
    id: positiveInteger(artifact, "id"),
    digest: matching(artifact, "digest", ARTIFACT_DIGEST_RE),
  }));
  assert.deepEqual(
    artifacts.map(({ name }) => name),
    RELEASE_TARGETS.map((target) => `native-${target}`),
    "Invalid artifacts inventory",
  );
  const runHead = "mirror_run_head_sha";

  return {
    mode,
    mirror_repo: matching(fields, "mirror_repo", REPO_RE),
    mirror_workflow: oneOf(fields, "mirror_workflow", [MIRROR_BUILD_PATH]),
    mirror_run_id: positiveInteger(fields, "mirror_run_id"),
    mirror_run_attempt: oneOf(fields, "mirror_run_attempt", [1]),
    mirror_event: oneOf(fields, "mirror_event", RELEASE_EVENTS),
    mirror_tag_sha: sha(fields, "mirror_tag_sha"),
    ...(fields[runHead] !== undefined && { [runHead]: sha(fields, runHead) }),
    mirror_tree_sha: sha(fields, "mirror_tree_sha"),
    artifacts,
  };
}

function parseBaseline(fields: Fields): BaselineTransition {
  const mode = oneOf(fields, "mode", [
    "none",
    "immutable",
    "last_mutable_baseline",
  ]);
  if (mode === "none")
    return {
      mode,
      tag: null,
      release_id: null,
      immutable: null,
      peeled_commit_sha: null,
      assets: [],
    };
  const tag = matching(fields, "tag", TAG_RE);
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  const release = {
    tag,
    release_id: positiveInteger(fields, "release_id"),
    peeled_commit_sha: sha(fields, "peeled_commit_sha"),
    assets: parseAssets(fields, "assets", [...native, ...distribution]),
  };

  return mode === "immutable"
    ? { mode, immutable: true, ...release }
    : { mode, immutable: false, ...release };
}

export const parseBuildProvenance = strict(parseProvenanceFields);

export const parseDraftIntent = strict<DraftIntentRecord>((fields) => {
  const header = parseHeader(fields);

  return {
    ...header,
    kind: oneOf(fields, "kind", ["draft_intent"]),
    created_at: timestamp(fields, "created_at"),
    updated_at: timestamp(fields, "updated_at"),
    publisher: parsePublisher(jsonRecord(fields.publisher)),
    ...parseDraftProgress(fields, header.version),
  };
});

export const parseCandidatePublication = strict<CandidatePublicationRecord>(
  (fields) => {
    const header = parseHeader(fields);
    const { native, distribution } = releaseAssetNames(header.version);
    const record = {
      ...header,
      kind: oneOf(fields, "kind", ["candidate_publication"]),
      request_id: matching(fields, "request_id", UUID_V4_RE),
      published_at: timestamp(fields, "published_at"),
      expires_at: timestamp(fields, "expires_at"),
      status: oneOf(fields, "status", [
        "held_prerelease",
        "bypassed_latest",
        "promoted",
      ]),
      release_id: positiveInteger(fields, "release_id"),
      immutable: oneOf(fields, "immutable", [true, false]),
      publisher: parseCandidatePublisher(jsonRecord(fields.publisher)),
      build_provenance: parseProvenanceFields(
        jsonRecord(fields.build_provenance),
      ),
      baseline_transition: parseBaseline(
        jsonRecord(fields.baseline_transition),
      ),
      assets: parseAssets(fields, "assets", [...native, ...distribution]),
    };
    assert.ok(record.expires_at > record.published_at, "Invalid expires_at");
    assertProvenanceTree(record.build_provenance, record.tree_sha);

    return record;
  },
);

export function assertProvenanceTree(
  provenance: BuildProvenance,
  tree: string,
): void {
  assert.ok(
    provenance.mode !== "mirror" || provenance.mirror_tree_sha === tree,
    "Mirror build tree differs from the signed release tree",
  );
}
