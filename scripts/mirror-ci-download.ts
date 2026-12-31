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
  redact,
  type Mirror,
  type MirrorEvent,
} from "./mirror-ci-lib.ts";
import { apiList, mirrorBuildTitle } from "./mirror-ci-poll.ts";
import type { RunObserver } from "./mirror-ci-poll.ts";
import { readZip } from "./packaging/artifact-zip.ts";
import { GIT_SHA_RE, peeledTagCommit } from "./packaging/github-api.ts";
import { RELEASE_TARGETS } from "./packaging/homebrew.ts";
import { matching, positiveInteger } from "./packaging/json-fields.ts";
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

function listArtifacts(
  mirror: Mirror,
  { id, runSha }: Pick<ResolvedBuild, "id" | "runSha">,
  names = RELEASE_TARGETS.map((target) => `native-${target}`),
): BuildArtifact[] {
  const listing = apiList(
    mirror,
    `actions/runs/${id}/artifacts?per_page=100`,
    "artifacts",
  );
  if (listing.length === 100) throw new Error(`Run ${id} has extra artifacts`);

  return names.map((name) => {
    const [artifact, ...others] = listing.filter((item) => item.name === name);
    if (artifact?.expired !== false || others.length)
      throw new Error(`Mirror run ${id} needs one unexpired ${name} artifact`);
    const { workflow_run: run } = artifact;
    if (!isRecord(run) || run.id !== id || run.head_sha !== runSha)
      throw new Error(`Artifact ${name} belongs to another workflow run`);

    return {
      name,
      id: positiveInteger(artifact, "id"),
      digest: matching(artifact, "digest", /^sha256:[0-9a-f]{64}$/),
    };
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

const SUMMARY_ARTIFACT = "macos-e2e-summary-shard-1";
const SUMMARY_FILE = "foreman-e2e-summary.json";
const REPORTED_JOBS = ["check", "macos-e2e", "macos-e2e-summary"];

type CiReport = { dir: string; source: string; env: NodeJS.ProcessEnv };

function writeCiReport(
  mirror: Mirror,
  { dir, source, env }: CiReport,
  [run, jobs]: Parameters<RunObserver>,
): void {
  const id = positiveInteger(run, "id");
  const runSha = matching(run, "head_sha", GIT_SHA_RE);
  const reported = REPORTED_JOBS.map((name) => {
    const job = jobs.find((item) => item.name === name);
    const { status = null, conclusion = null } = job ?? {};

    return [name, { status, conclusion }] as const;
  });
  const result = {
    run_id: id,
    run_attempt: run.run_attempt,
    head_sha: runSha,
    source_sha: source,
    source_run: `${env.GITHUB_RUN_ID}:${env.GITHUB_RUN_ATTEMPT}`,
    html_url: run.html_url,
    conclusion: run.conclusion,
    jobs: Object.fromEntries(reported),
  };

  const save = (value: object) =>
    writeFileSync(join(dir, "mirror-ci-result.json"), JSON.stringify(value));

  mkdirSync(dir, { recursive: true });
  save(result);
  const [, ...e2e] = reported;
  if (e2e.every(([, { conclusion }]) => conclusion === "success")) return;
  if (run.run_attempt !== 1)
    throw new Error(`Mirror run ${id} was re-run; its artifacts are ambiguous`);
  const path = `actions/runs/${id}/artifacts?per_page=100`;
  const uploaded = apiList(mirror, path, "artifacts");
  if (!uploaded.some(({ name }) => name === SUMMARY_ARTIFACT))
    return save({ ...result, summary_artifact_missing: true });
  const artifacts = listArtifacts(mirror, { id, runSha }, [SUMMARY_ARTIFACT]);
  const temp = mkdtempSync(join(tmpdir(), "foreman-mirror-summary-"));
  try {
    for (const artifact of artifacts) {
      const zip = downloadArtifact(mirror, artifact, temp);
      for (const [name, bytes] of readZip(zip, [SUMMARY_FILE]))
        writeFileSync(join(dir, name), bytes);
    }
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

/** Saves what the reporter workflow reads. A failure to save it never changes the CI verdict. */
export const ciReporter =
  (mirror: Mirror, report: CiReport): RunObserver =>
  (...observed) => {
    try {
      writeCiReport(mirror, report, observed);
    } catch (error) {
      const message = redact(mirror, String(error));
      mirror.runtime.warn(`Incomplete mirror CI report: ${message}`);
    }
  };
