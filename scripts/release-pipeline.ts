import assert from "node:assert/strict";
import { jsonRecord } from "./distribution/json.ts";
import { GIT_SHA_RE, hasHttpStatus } from "./packaging/github-api.ts";
import {
  findRelease,
  latestRelease,
  releaseById,
} from "./packaging/github-release.ts";
import { DEFAULT_REPO, RELEASE_TARGETS } from "./packaging/homebrew.ts";
import {
  matching,
  nonNegativeInteger,
  optionalText,
  positiveInteger,
  rows,
  text,
  type Fields,
} from "./packaging/json-fields.ts";
import {
  parsePromotionRecord,
  type PromotionRecord,
} from "./packaging/promotion-record.ts";
import {
  parseCandidatePublication,
  parseDraftIntent,
  TAG_RE,
  type CandidatePublicationRecord,
  type DraftIntentRecord,
} from "./packaging/release-records.ts";
import type { Command } from "./release.ts";

const MIRROR_REPO = "vulcancodehq/foreman-public";
const SANDBOX_REPO = "vulcancodehq/foreman-sandbox";
const BINARIES_WORKFLOW = ".github/workflows/release-binaries.yml";
/** How long after a verification ends its promotion run may still be created. */
const DISPATCH_MS = 60_000;
const RUN_JQ =
  "{id, status, conclusion, created_at, run_started_at, updated_at, head_sha, display_title}";
const JOBS_JQ =
  "{total_count, jobs: [.jobs[] | {name, status, conclusion, started_at}]}";

export type StageStatus =
  "waiting" | "in_progress" | "success" | "failed" | "skipped";

export interface Job {
  name: string;
  status: StageStatus;
  started: number | null;
}

export interface Run {
  id: number;
  status: StageStatus;
  url: string;
  title: string;
  head: string;
  created: number;
  started: number;
  updated: number;
}

function conclude(fields: Fields): StageStatus {
  if (text(fields, "status") !== "completed") return "in_progress";
  const conclusion = text(fields, "conclusion");
  if (conclusion === "skipped") return "skipped";

  return ["success", "neutral"].includes(conclusion) ? "success" : "failed";
}

function time(fields: Fields, key: string): number {
  const value = Date.parse(text(fields, key));
  assert.ok(!Number.isNaN(value), `Invalid ${key}`);

  return value;
}

function parseRun(repo: string, fields: Fields): Run {
  const id = positiveInteger(fields, "id");

  return {
    id,
    status: conclude(fields),
    url: `https://github.com/${repo}/actions/runs/${id}`,
    title: optionalText(fields, "display_title") ?? "",
    head: matching(fields, "head_sha", GIT_SHA_RE),
    created: time(fields, "created_at"),
    started: time(
      fields,
      fields.run_started_at ? "run_started_at" : "created_at",
    ),
    updated: time(fields, "updated_at"),
  };
}

function ifPresent<T>(read: () => T): T | null {
  try {
    return read();
  } catch (error) {
    if (hasHttpStatus(error, 404)) return null;
    throw error;
  }
}

export function githubReader(cmd: Command) {
  const objects = new Map<string, Fields>();

  const get = (repo: string, path: string, jq = "."): Fields =>
    jsonRecord(
      JSON.parse(cmd("gh", ["api", `repos/${repo}/${path}`, "--jq", jq])),
    );

  const object = (path: string): Fields => {
    const found = objects.get(path) ?? get(DEFAULT_REPO, path);
    objects.set(path, found);

    return found;
  };

  return {
    cmd,
    get,
    object,
    runs: (repo: string, workflow: string, query = ""): Run[] =>
      rows(
        get(
          repo,
          `actions/workflows/${workflow}/runs?per_page=100${query}`,
          `{workflow_runs: [.workflow_runs[] | ${RUN_JQ}]}`,
        ),
        "workflow_runs",
      ).map((fields) => parseRun(repo, fields)),
    run: (repo: string, id: number) =>
      ifPresent(() => parseRun(repo, get(repo, `actions/runs/${id}`, RUN_JQ))),
    jobs(repo: string, run: Run | null): Job[] {
      if (!run) return [];
      const path = `actions/runs/${run.id}/jobs?per_page=100`;
      const page = get(repo, path, JOBS_JQ);
      const jobs = rows(page, "jobs");
      assert.ok(
        nonNegativeInteger(page, "total_count") <= jobs.length,
        `Job listing of ${run.url} is truncated`,
      );

      return jobs.map((job) => ({
        name: text(job, "name"),
        status: conclude(job),
        started: job.started_at ? time(job, "started_at") : null,
      }));
    },
  };
}

export type Reader = ReturnType<typeof githubReader>;

function readRecords(github: Reader) {
  const ref = ifPresent(() =>
    github.get(DEFAULT_REPO, "git/ref/foreman/release-state"),
  );

  const sha = (fields: Fields) => matching(fields, "sha", GIT_SHA_RE);

  const files = new Map<string, string>();
  if (ref) {
    const commit = github.object(`git/commits/${sha(jsonRecord(ref.object))}`);
    const listing = github.object(
      `git/trees/${sha(jsonRecord(commit.tree))}?recursive=1`,
    );
    assert.equal(
      listing.truncated,
      false,
      "Release state listing is truncated",
    );
    for (const entry of rows(listing, "tree"))
      if (entry.type === "blob") files.set(text(entry, "path"), sha(entry));
  }

  const read = <T>(path: string, parse: (value: unknown) => T): T | null => {
    const id = files.get(path);
    if (!id) return null;
    const { encoding, content } = github.object(`git/blobs/${id}`);
    assert.ok(encoding === "base64" && typeof content === "string");

    return parse(JSON.parse(Buffer.from(content, "base64").toString("utf8")));
  };

  const newestTags = (directory: string) =>
    [...files.keys()]
      .filter(
        (path) => path.startsWith(`${directory}/`) && path.endsWith(".json"),
      )
      .map((path) => path.slice(directory.length + 1, -".json".length))
      .filter((tag) => TAG_RE.test(tag))
      .sort((a, b) => compareTags(b, a));

  return {
    drafts: newestTags("drafts"),
    candidates: newestTags("candidates"),
    draft: (tag: string) => read(`drafts/${tag}.json`, parseDraftIntent),
    candidate: (tag: string) =>
      read(`candidates/${tag}.json`, parseCandidatePublication),
    promotion: (id: string) =>
      read(`promotions/${id}.json`, parsePromotionRecord),
  };
}

export const compareTags = (a: string, b: string) =>
  a.localeCompare(b, "en", { numeric: true });

export const isActive = (run: { status: StageStatus } | null | undefined) =>
  run?.status === "in_progress";

export function readWorld(github: Reader) {
  const records = readRecords(github);
  const latest = latestRelease(github.cmd)?.tag ?? null;
  const prereleases = github
    .cmd("gh", [
      "api",
      "--paginate",
      `repos/${DEFAULT_REPO}/releases?per_page=100`,
      "--jq",
      ".[] | select(.prerelease and (.draft | not)) | .tag_name",
    ])
    .split("\n")
    .filter((tag) => TAG_RE.test(tag));
  const open = new Set([...prereleases, ...(latest ? [latest] : [])]);

  return {
    records,
    latest,
    held: [...open]
      .filter((tag) => {
        const candidate = records.candidate(tag);

        return candidate
          ? candidate.status === "held_prerelease"
          : tag !== latest && !records.drafts.includes(tag);
      })
      .sort((a, b) => compareTags(b, a)),
    releaseRuns: github.runs(DEFAULT_REPO, "release.yml", "&branch=main"),
  };
}

export type World = ReturnType<typeof readWorld>;

export function resolveTag(world: World): string {
  const { records, latest, held, releaseRuns } = world;
  const active = releaseRuns.find(isActive);
  const recorded = [
    ...records.drafts.map(records.draft),
    ...records.candidates.slice(0, 1).map(records.candidate),
  ].find((record) => active && record?.publisher.run_id === active.id);
  const current = recorded?.tag ?? records.drafts[0];
  if (current) return current;
  assert.ok(
    !active,
    `${active?.url} has not recorded its tag yet: pass the tag, or retry shortly`,
  );
  const tag =
    held.find((entry) => records.candidates.includes(entry)) ??
    records.candidates[0] ??
    latest;
  assert.ok(tag, "No release or active release run found");

  return tag;
}

export interface ReleaseQuery {
  tag: string;
  /** Set after a dispatch: the first later release.yml run belongs to the tag. */
  afterRunId?: number | undefined;
}

type TagRecord = CandidatePublicationRecord | DraftIntentRecord | null;

function findReleaseRun(
  github: Reader,
  { releaseRuns }: World,
  {
    record,
    afterRunId = Infinity,
  }: { record: TagRecord } & Partial<ReleaseQuery>,
): Run | null {
  if (!record) return releaseRuns.findLast(({ id }) => id > afterRunId) ?? null;
  const { publisher, checked_parent_sha, release_commit_sha } = record;
  const heads = [checked_parent_sha, release_commit_sha];
  const recorded =
    publisher.workflow === BINARIES_WORKFLOW
      ? null
      : github.run(DEFAULT_REPO, publisher.run_id);

  return (
    recorded ?? releaseRuns.find(({ head }) => heads.includes(head)) ?? null
  );
}

/** Reads the run whose `publish` job publishes the release. */
function readPublication(
  github: Reader,
  record: TagRecord,
  releaseRun: Run | null,
) {
  const repair =
    record?.publisher.workflow === BINARIES_WORKFLOW
      ? github.run(DEFAULT_REPO, record.publisher.run_id)
      : null;
  const run = repair ?? releaseRun;
  const provenance =
    record && "build_provenance" in record ? record.build_provenance : null;

  return { provenance, run, jobs: github.jobs(DEFAULT_REPO, run) };
}

const targetJobs = (jobs: Job[]) =>
  jobs.filter(({ name }) =>
    RELEASE_TARGETS.some((target) => name.endsWith(`build (${target})`)),
  );

function findBuild(
  github: Reader,
  tag: string,
  publication: ReturnType<typeof readPublication>,
) {
  const { provenance } = publication;
  const jobs = targetJobs(publication.jobs);
  if (!provenance && jobs.length)
    return { local: true, run: publication.run, jobs };
  const local = provenance?.mode === "local_fallback";
  const repo = local ? DEFAULT_REPO : MIRROR_REPO;
  const id = local ? provenance.run_id : provenance?.mirror_run_id;
  const run = id
    ? github.run(repo, id)
    : (github.runs(repo, "build-binaries.yml", `&branch=${tag}`)[0] ?? null);

  return { local, run, jobs: targetJobs(github.jobs(repo, run)) };
}

function findVerification(
  github: Reader,
  tag: string,
  { candidate, promotion }: Consumed,
): { run: Run | null; runs: Run[] } {
  if (candidate?.status === "bypassed_latest") return { run: null, runs: [] };
  if (promotion)
    return {
      run: github.run(SANDBOX_REPO, promotion.sandbox_run_id),
      runs: [],
    };
  const query = "&event=repository_dispatch";
  const runs = github.runs(SANDBOX_REPO, "verify-candidate.yml", query);
  const prefix = `Verify ${tag} promote=true`;
  const title = candidate
    ? `${prefix} request=${candidate.request_id}`
    : prefix;
  const run = runs.find((entry) => `${entry.title} `.startsWith(`${title} `));

  return { run: run ?? null, runs };
}

interface Consumed {
  candidate: CandidatePublicationRecord | null;
  promotion: PromotionRecord | null;
}

const onlyOne = <T>(items: T[]): T | null =>
  items.length === 1 ? (items[0] ?? null) : null;

const mayPromoteWithin = (run: Run, [from, until]: [number, number]) =>
  run.created < until && (isActive(run) || run.updated > from - DISPATCH_MS);

/**
 * promote-release.yml runs do not name their tag. Time identifies only the one
 * that the sandbox dispatches from its evidence job, and only if no other
 * verification or promotion shares that window. Manual runs are not matched.
 */
function findPromotionRun(
  github: Reader,
  promotion: PromotionRecord | null,
  { run, runs, jobs }: { run: Run | null; runs: Run[]; jobs: Job[] },
): Run | null {
  if (promotion) return github.run(DEFAULT_REPO, promotion.promoter.run_id);
  const from = jobs.find(({ name }) => name === "evidence")?.started;
  if (run?.status !== "success" || !from) return null;
  const others = runs.filter(
    ({ id, title }) =>
      id !== run.id && /^Verify \S+ promote=true(?:\s|$)/.test(title),
  );
  const until = run.updated + DISPATCH_MS;
  if (others.some((other) => mayPromoteWithin(other, [from, until])))
    return null;
  const matches = github
    .runs(DEFAULT_REPO, "promote-release.yml", "&branch=main")
    .filter(({ created }) => created >= from && created <= until);

  return onlyOne(matches);
}

function findViewerRun(github: Reader, run: Run | null): string | null {
  if (!run) return null;
  const path = `actions/runs/${run.id}/artifacts?per_page=100`;
  const jq = "{artifacts: [.artifacts[] | {name}]}";
  const page = github.get(SANDBOX_REPO, path, jq);
  const ids = rows(page, "artifacts").map(
    (artifact) =>
      /^(e2e-run-[\w-]+?)(?:-triage)?$/.exec(text(artifact, "name"))?.[1],
  );

  return ids.find((id) => id !== undefined) ?? null;
}

/** Reads every hop of one release. Throws when nothing exists for the tag. */
export function correlate(
  github: Reader,
  world: World,
  { tag, afterRunId }: ReleaseQuery,
) {
  const { records, latest } = world;
  const draft = records.draft(tag);
  const candidate = records.candidate(tag);
  const promotion = candidate && records.promotion(candidate.request_id);
  const record = candidate ?? draft;
  const releaseId = record?.release_id;
  const release = releaseId
    ? ifPresent(() => releaseById(github.cmd, releaseId))
    : findRelease(github.cmd, tag);
  const dispatched = afterRunId !== undefined;
  assert.ok(
    record !== null || release !== null || dispatched,
    `No release found for ${tag}`,
  );
  const releaseRun = findReleaseRun(github, world, { record, afterRunId });
  const publication = readPublication(github, record, releaseRun);
  const verification = findVerification(github, tag, { candidate, promotion });
  const verify = {
    ...verification,
    jobs: github.jobs(SANDBOX_REPO, verification.run),
  };

  return {
    tag,
    dispatched,
    latest,
    draft,
    candidate,
    promotion,
    release,
    releaseRun,
    publication,
    build: findBuild(github, tag, publication),
    verify,
    promoteRun: findPromotionRun(github, promotion, verify),
    viewerRun: findViewerRun(github, verification.run),
  };
}

export type Evidence = ReturnType<typeof correlate>;
