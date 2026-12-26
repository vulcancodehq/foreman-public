import assert from "node:assert/strict";
import { jsonRecord } from "./distribution/json.ts";
import { mirrorBuildTitle } from "./mirror-ci-poll.ts";
import { GIT_SHA_RE } from "./packaging/github-api.ts";
import {
  findRelease,
  latestRelease,
  releaseById,
} from "./packaging/github-release.ts";
import { DEFAULT_REPO, RELEASE_TARGETS } from "./packaging/homebrew.ts";
import { matching, rows, text, type Fields } from "./packaging/json-fields.ts";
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
import {
  githubReader,
  ifPresent,
  type Job,
  type Reader,
  type Run,
  type StageStatus,
} from "./release-github.ts";

export { githubReader, type Job, type Reader, type Run, type StageStatus };

const MIRROR_REPO = "vulcancodehq/foreman-public";
const SANDBOX_REPO = "vulcancodehq/foreman-sandbox";
const BINARIES_WORKFLOW = ".github/workflows/release-binaries.yml";
/** How long after a verification ends its promotion run may still be created. */
const DISPATCH_MS = 60_000;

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

  const newestTags = (dir: string) =>
    [...files.keys()]
      .filter((p) => p.startsWith(`${dir}/`) && p.endsWith(".json"))
      .map((p) => p.slice(dir.length + 1, -5))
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

/** A held prerelease older than a `latest` that was not published by hand is abandoned. */
export const isSupersededHold = (
  { supersededBy }: { supersededBy: string | null },
  tag: string,
) => supersededBy !== null && compareTags(supersededBy, tag) > 0;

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

  const supersededBy =
    latest && records.candidate(latest)?.status !== "held_prerelease"
      ? latest
      : null;

  const isHeld = (tag: string) => {
    if (isSupersededHold({ supersededBy }, tag)) return false;
    const candidate = records.candidate(tag);

    return candidate
      ? candidate.status === "held_prerelease"
      : tag !== latest && !records.drafts.includes(tag);
  };

  return {
    records,
    latest,
    supersededBy,
    held: [...open].filter(isHeld).sort((a, b) => compareTags(b, a)),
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
    held[0] ??
    records.candidates.find((entry) => !isSupersededHold(world, entry)) ??
    latest;
  assert.ok(tag, "No release or active release run found");

  return tag;
}

export interface ReleaseQuery {
  tag: string;
  /** Set after a dispatch: the first later release.yml run belongs to the tag. */
  afterRunId?: number | undefined;
  /** Set after a reauthorization dispatch: ignore the superseded request ID until renewed. */
  afterRequestId?: string | undefined;
  /** Set with `afterRequestId`: the first later release-binaries.yml run owns the renewal. */
  afterBinariesRunId?: number | undefined;
  /** Set with `afterBinariesRunId`: binds tracking to this caller's exact reauthorization dispatch. */
  retryId?: string | undefined;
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

function findUnrecordedBuild(github: Reader, tag: string): Run | null {
  const runs = (branch: string) =>
    github.runs(MIRROR_REPO, "build-binaries.yml", `&branch=${branch}`);

  const title = mirrorBuildTitle(tag);

  return (
    runs("main").find((run) => run.title === title) ?? runs(tag)[0] ?? null
  );
}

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
  const run = id ? github.run(repo, id) : findUnrecordedBuild(github, tag);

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
  const until = run.updated + DISPATCH_MS;
  const overlaps = runs.some(
    (other) =>
      other.id !== run.id &&
      /^Verify \S+ promote=true(?:\s|$)/.test(other.title) &&
      mayPromoteWithin(other, [from, until]),
  );
  if (overlaps) return null;

  return onlyOne(
    github
      .runs(DEFAULT_REPO, "promote-release.yml", "&branch=main")
      .filter(({ created }) => created >= from && created <= until),
  );
}

function findViewerRun(github: Reader, run: Run | null): string | null {
  if (!run) return null;
  const page = github.get(
    SANDBOX_REPO,
    `actions/runs/${run.id}/artifacts?per_page=100`,
    "{artifacts: [.artifacts[] | {name}]}",
  );
  for (const artifact of rows(page, "artifacts")) {
    const id = /^(e2e-run-[\w-]+?)(?:-triage)?$/.exec(
      text(artifact, "name"),
    )?.[1];
    if (id) return id;
  }

  return null;
}

export const reauthorizeTitle = (tag: string, retryId?: string) =>
  `Release Native Binaries ${tag} (reauthorize)${retryId ? ` retry=${retryId}` : ""}`;

export const matchesBinariesTag = (run: Run, tag: string) =>
  run.title === `Release Native Binaries ${tag}` ||
  run.title === reauthorizeTitle(tag) ||
  run.title.startsWith(`${reauthorizeTitle(tag)} retry=`);

export const isAmbiguousBinariesRun = (run: Run) =>
  !/^Release Native Binaries v[0-9]+\.[0-9]+\.[0-9]+(?: \(reauthorize\)(?: retry=\S+)?)?$/.test(
    run.title,
  );

function findReauthorizeRun(
  github: Reader,
  query: Pick<ReleaseQuery, "tag" | "afterBinariesRunId" | "retryId">,
): Run | null {
  const { tag, afterBinariesRunId, retryId } = query;
  if (afterBinariesRunId === undefined) return null;
  const title = reauthorizeTitle(tag, retryId);

  return (
    github
      .runs(DEFAULT_REPO, "release-binaries.yml", "&branch=main")
      .findLast((run) => run.id > afterBinariesRunId && run.title === title) ??
    null
  );
}

function resolveRenewal(
  github: Reader,
  candidate: CandidatePublicationRecord | null,
  query: Pick<
    ReleaseQuery,
    "tag" | "afterRequestId" | "afterBinariesRunId" | "retryId"
  >,
) {
  const { tag, afterRequestId, retryId } = query;
  const run = findReauthorizeRun(github, query);
  if (afterRequestId === undefined)
    return { candidate, reauthorizePending: false, reauthorizeRun: run };
  let current = candidate;

  const unchanged = () => current?.request_id === afterRequestId;

  if (unchanged() && run?.status === "success") {
    const refreshed = readRecords(github).candidate(tag);
    if (refreshed && refreshed.request_id !== afterRequestId)
      current = refreshed;
  }
  const reauthorizePending =
    unchanged() || (retryId !== undefined && run?.status !== "success");

  return { candidate: current, reauthorizePending, reauthorizeRun: run };
}

/** Reads every hop of one release. Throws when nothing exists for the tag. */
export function correlate(github: Reader, world: World, query: ReleaseQuery) {
  const { tag, afterRunId } = query;
  const { records, latest } = world;
  const draft = records.draft(tag);
  const { candidate, reauthorizePending, reauthorizeRun } = resolveRenewal(
    github,
    records.candidate(tag),
    query,
  );
  const promotion = candidate && records.promotion(candidate.request_id);
  const record = candidate ?? draft;
  const releaseId = record?.release_id;
  const release = releaseId
    ? ifPresent(() => releaseById(github.cmd, releaseId))
    : findRelease(github.cmd, tag);
  const dispatched = afterRunId !== undefined;
  assert.ok(record ?? release ?? dispatched, `No release found for ${tag}`);
  const releaseRun = findReleaseRun(github, world, { record, afterRunId });
  const publication = readPublication(github, record, releaseRun);
  const verification = reauthorizePending
    ? { run: null, runs: [] }
    : findVerification(github, tag, { candidate, promotion });
  const verify = {
    ...verification,
    jobs: github.jobs(SANDBOX_REPO, verification.run),
  };

  return {
    tag,
    dispatched,
    reauthorizePending,
    reauthorizeRun,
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
