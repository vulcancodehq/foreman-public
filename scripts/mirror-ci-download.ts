import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { isRecord, jsonRecord } from "./distribution/json.ts";
import {
  api,
  downloadApi,
  type Mirror,
  type MirrorEvent,
} from "./mirror-ci-lib.ts";
import { apiList, mirrorBuildTitle } from "./mirror-ci-poll.ts";
import { readZip } from "./packaging/artifact-zip.ts";
import { peeledTagCommit } from "./packaging/github-api.ts";
import { RELEASE_TARGETS } from "./packaging/homebrew.ts";
import {
  MIRROR_BUILD_PATH,
  parseBuildProvenance,
  type BuildArtifact,
  type BuildProvenance,
} from "./packaging/release-records.ts";
import { sha256 } from "./packaging/reviewed-notices.ts";

export interface ExpectedBuild {
  tag: string;
  id: number;
  /** The commit of the mirror tag. */
  sha: string;
  /** The commit of the ref that the run was dispatched on. Defaults to `sha`. */
  runSha?: string;
  tree: string;
  event: MirrorEvent;
}

type ResolvedBuild = Required<ExpectedBuild>;

function verifySource(mirror: Mirror, { tag, sha, tree }: ResolvedBuild): void {
  if (peeledTagCommit((path) => api(mirror, path), tag) !== sha)
    throw new Error(`Mirror tag ${tag} does not resolve to ${sha}`);
  if (jsonRecord(api(mirror, `git/commits/${sha}`).tree).sha !== tree)
    throw new Error(`Mirror tag ${tag} does not hold the signed tree ${tree}`);
}

// GitHub lists artifacts per run, not per attempt, so only a first attempt can own them all.
function verifyRun(mirror: Mirror, build: ResolvedBuild): void {
  const { tag, id, sha, runSha, event } = build;
  const isTitled = event === "workflow_dispatch" || runSha !== sha;
  const expected = {
    id,
    path: MIRROR_BUILD_PATH,
    head_sha: runSha,
    event,
    status: "completed",
    conclusion: "success",
    run_attempt: 1,
    ...(isTitled ? { display_title: mirrorBuildTitle(tag) } : {}),
  };
  const run = api(mirror, `actions/runs/${id}`);
  for (const [field, value] of Object.entries(expected))
    if (run[field] !== value)
      throw new Error(`Mirror run ${id} does not have ${field} ${value}`);
}

function listArtifacts(mirror: Mirror, { id, runSha }: ResolvedBuild) {
  const listing = apiList(
    mirror,
    `actions/runs/${id}/artifacts?per_page=100`,
    "artifacts",
  );
  if (listing.length === 100) throw new Error(`Run ${id} has extra artifacts`);

  return RELEASE_TARGETS.map((target) => {
    const name = `native-${target}`;
    const [artifact, ...others] = listing.filter((item) => item.name === name);
    if (artifact?.expired !== false || others.length)
      throw new Error(`Mirror run ${id} needs one unexpired ${name} artifact`);
    const { workflow_run: run } = artifact;
    if (!isRecord(run) || run.id !== id || run.head_sha !== runSha)
      throw new Error(`Artifact ${name} belongs to another workflow run`);

    return { name, id: artifact.id, digest: artifact.digest };
  });
}

/** Downloads an artifact ZIP by ID and refuses bytes that differ from its digest. */
export function downloadArtifact(
  mirror: Mirror,
  { name, id, digest }: BuildArtifact,
  temp: string,
): Buffer {
  const file = join(temp, `${name}.zip`);
  downloadApi(mirror, `actions/artifacts/${id}/zip`, file);
  const zip = readFileSync(file);
  if (`sha256:${sha256(zip)}` !== digest)
    throw new Error(`Artifact ${name} does not match its digest ${digest}`);

  return zip;
}

/** Writes the native files of one verified first-attempt build and returns its provenance. */
export function downloadBuild(
  mirror: Mirror,
  build: ExpectedBuild,
  outDir: string,
): BuildProvenance {
  const expected = { ...build, runSha: build.runSha ?? build.sha };
  verifySource(mirror, expected);
  verifyRun(mirror, expected);
  const provenance = parseBuildProvenance({
    mode: "mirror",
    mirror_repo: mirror.repo,
    mirror_workflow: MIRROR_BUILD_PATH,
    mirror_run_id: expected.id,
    mirror_run_attempt: 1,
    mirror_event: expected.event,
    mirror_tag_sha: expected.sha,
    mirror_run_head_sha: expected.runSha,
    mirror_tree_sha: expected.tree,
    artifacts: listArtifacts(mirror, expected),
  });
  if (provenance.mode !== "mirror") throw new Error("Expected a mirror build");
  const temp = mkdtempSync(join(tmpdir(), "foreman-mirror-artifacts-"));
  try {
    const files = provenance.artifacts.flatMap((artifact) => {
      const target = artifact.name.slice("native-".length);
      const archive = `foreman-${expected.tag.slice(1)}-${target}.tar.gz`;
      const zip = downloadArtifact(mirror, artifact, temp);

      return [...readZip(zip, [archive, `${archive}.sha256`])];
    });
    mkdirSync(outDir, { recursive: true });
    for (const [name, bytes] of files)
      writeFileSync(join(outDir, name), bytes, { flag: "wx" });

    return provenance;
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}
