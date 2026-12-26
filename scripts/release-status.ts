import assert from "node:assert/strict";
import { parseArgs } from "node:util";
import { DEFAULT_REPO, RELEASE_TARGETS } from "./packaging/homebrew.ts";
import {
  releaseAssetNames,
  TAG_RE,
  type CandidatePublicationRecord,
} from "./packaging/release-records.ts";
import {
  compareTags,
  correlate,
  githubReader,
  isActive,
  readWorld,
  resolveTag,
  type Evidence,
  type Job,
  type Reader,
  type ReleaseQuery,
  type Run,
  type StageStatus,
} from "./release-pipeline.ts";
import {
  createStatusPrinter,
  errorMessage,
  LIVE_HOST,
  parseTimers,
  stageDuration,
  TIMER_OPTIONS,
  type ReleaseState,
  type ReleaseStatus,
  type Stage,
  type StatusHost,
} from "./release-display.ts";

export {
  errorMessage,
  LIVE_HOST,
  parseTimers,
  TIMER_OPTIONS,
  type ReleaseState,
  type ReleaseStatus,
  type Stage,
  type StatusHost,
};

const ARTIFACTS_URL = "https://foreman-artifacts.vulcancode.dev";
const AUTHORIZATION_MS = 48 * 60 * 60_000;
/** How long the next workflow may take to appear before the release counts as stopped. */
const HANDOFF_MS = 10 * 60_000;
const REAUTHORIZE_VISIBILITY_MS = 60_000;

type Verdict = Pick<ReleaseStatus, "state" | "reason">;

const verdict = (state: ReleaseState, reason: string): Verdict => ({
  state,
  reason,
});

function unverifiedVerdict(
  { publication: { run }, reauthorizeRun }: Evidence,
  candidate: CandidatePublicationRecord,
  now: number,
): Verdict {
  if (reauthorizeRun?.status === "failed")
    return verdict("failed", "reauthorization workflow failed after renewal");
  const requested = Math.max(
    Date.parse(candidate.published_at),
    Date.parse(candidate.expires_at) - AUTHORIZATION_MS,
  );
  if (run?.status === "failed" && run.updated > requested)
    return verdict("failed", "publishing workflow failed after publication");

  return isActive(reauthorizeRun) ||
    isActive(run) ||
    now - requested < HANDOFF_MS
    ? verdict("in_progress", "waiting for verify-candidate to start")
    : verdict("held", "no verify-candidate run found for this request");
}

function reauthorizeVerdict(reauthorizeRun: Run | null, now: number): Verdict {
  if (reauthorizeRun?.status === "failed")
    return verdict("failed", "reauthorization workflow failed");
  if (reauthorizeRun && !isActive(reauthorizeRun))
    return now - reauthorizeRun.updated < REAUTHORIZE_VISIBILITY_MS
      ? verdict("in_progress", "waiting for renewed request record")
      : verdict(
          "held",
          "reauthorization completed without renewing the request",
        );

  return verdict("in_progress", "waiting for reauthorization");
}

function heldVerdict(
  evidence: Evidence,
  candidate: CandidatePublicationRecord,
  now: number,
): Verdict {
  const { verify, promoteRun } = evidence;
  if (!verify.run) return unverifiedVerdict(evidence, candidate, now);
  if (isActive(verify.run))
    return verdict("in_progress", "verify-candidate is running");
  if (verify.run.status !== "success")
    return verdict("held", "verify-candidate did not pass");
  if (promoteRun?.status === "failed")
    return verdict("failed", "promote-release failed");
  const last = promoteRun?.updated ?? verify.run.updated;

  return isActive(promoteRun) || now - last < HANDOFF_MS
    ? verdict("in_progress", "waiting for the promotion")
    : verdict("held", "verified, but not promoted");
}

function unpublishedVerdict(evidence: Evidence, now: number): Verdict {
  const { draft, publication, build, dispatched } = evidence;
  const runs = [publication.run, build.local ? null : build.run]
    .filter((run) => run !== null)
    .sort((a, b) => b.created - a.created);
  const broken = runs.find(({ status }) => status === "failed");
  if (broken && (broken === runs[0] || !runs.some(isActive)))
    return verdict("failed", `failed before publication: ${broken.url}`);
  if (runs.some(isActive))
    return verdict("in_progress", "the release is being built and published");
  const last = Math.max(
    draft ? Date.parse(draft.updated_at) : 0,
    ...runs.map(({ updated }) => updated),
  );

  return (last ? now - last < HANDOFF_MS : dispatched)
    ? verdict("in_progress", "waiting for the next release step")
    : verdict("failed", "the release stopped before publication");
}

function candidateVerdict(
  evidence: Evidence,
  candidate: CandidatePublicationRecord,
  now: number,
): Verdict {
  if (evidence.reauthorizePending)
    return reauthorizeVerdict(evidence.reauthorizeRun, now);
  if (candidate.status === "promoted")
    return verdict("promoted", "promotion recorded");
  if (candidate.status === "bypassed_latest")
    return verdict("bypassed", "published with the promotion gate off");

  return heldVerdict(evidence, candidate, now);
}

function decide(evidence: Evidence, now: number): Verdict {
  const { candidate, draft, release } = evidence;
  if (candidate) return candidateVerdict(evidence, candidate, now);
  if (draft || !release || release.draft)
    return unpublishedVerdict(evidence, now);

  return release.prerelease
    ? verdict("held", "prerelease without release state records")
    : verdict("promoted", "published without release state records");
}

type Context = Evidence & Verdict;

interface Description {
  status: StageStatus;
  detail: string;
  run?: Run | null;
  job?: Job | null;
  url?: string | null;
}

const absent = ({ state }: Context): StageStatus =>
  state === "promoted" || state === "bypassed" ? "skipped" : "waiting";

const statusOf = (jobs: Job[], name: string) =>
  jobs.find((job) => job.name === name)?.status;

const viewerUrl = ({ viewerRun }: Evidence) =>
  `${ARTIFACTS_URL}/${viewerRun ? `runs/${viewerRun}` : "releases"}`;

function describeRelease(context: Context): Description {
  const { releaseRun: run, publication } = context;
  if (!run)
    return { status: absent(context), detail: "no release.yml run found" };
  const releaseJob =
    run === publication.run
      ? (publication.jobs.find(({ name }) => name === "release") ?? null)
      : null;
  const current = publication.jobs.filter(
    ({ status }) => status === run.status && status !== "success",
  );
  if (releaseJob) {
    const downstream = current
      .filter(({ name }) => name !== "release")
      .map(({ name }) => name)
      .join(", ");
    const detail =
      releaseJob.status === "success" && downstream
        ? `release succeeded; ${downstream} ${run.status}`
        : releaseJob.status;

    return { status: releaseJob.status, detail, run, job: releaseJob };
  }
  const names = current.map(({ name }) => name).join(", ");
  const detail = run === publication.run && names ? names : run.status;

  return { status: run.status, detail, run };
}

function localBuildStatus({ run, jobs }: Evidence["build"]) {
  const statuses = jobs.map(({ status }) => status);
  if (!run) return null;
  if (statuses.includes("failed")) return "failed";
  if (statuses.includes("in_progress")) return "in_progress";
  const built = statuses.filter((status) => status === "success").length;

  return built === RELEASE_TARGETS.length ? "success" : run.status;
}

function describeBuild(context: Context): Description {
  const { candidate, build } = context;
  const { local, run, jobs } = build;
  const done = jobs.filter(({ status }) => status === "success").length;
  const current = local ? localBuildStatus(build) : run?.status;
  const status = candidate ? "success" : (current ?? absent(context));
  const progress = run ? `${done}/${RELEASE_TARGETS.length} targets` : "no run";

  return {
    status,
    detail: `${progress}${local ? " (local fallback)" : ""}`,
    run,
  };
}

function publicationLabel({ candidate, release }: Context): string {
  if (!release) return "no GitHub release";
  if (release.draft) return "draft";
  if (candidate?.status === "bypassed_latest") return "bypassed";
  if (release.prerelease) return "held prerelease";

  return candidate?.status === "held_prerelease"
    ? "published, but its record is still held_prerelease"
    : "promoted";
}

function publishJob({ jobs }: Evidence["publication"]): Job | null {
  return jobs.find(({ name }) => /\bpublish$/.test(name)) ?? null;
}

function publishJobStatus(
  publication: Evidence["publication"],
  state: ReleaseState,
): StageStatus {
  const job = publishJob(publication);

  return (
    job?.status ??
    (state === "failed" && !publication.run ? "failed" : "waiting")
  );
}

function describePublish(context: Context): Description {
  const { candidate, draft, release, tag, state, publication } = context;
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  const total = native.length + distribution.length;
  const job = publishJob(publication);
  const pending = publishJobStatus(publication, state);
  const recorded = draft ? [draft.status] : [];
  const label = publicationLabel(context);
  if (!release)
    return {
      status: candidate ? "success" : pending,
      detail: [label, ...recorded].join(", "),
      job,
    };
  const published = !release.draft && !draft;
  const assets = `${release.assets.length}/${total} assets`;
  const mutability = release.immutable ? "immutable" : "mutable";

  return {
    status: published ? "success" : pending,
    detail: [assets, label, mutability, ...recorded].join(", "),
    job,
    url: `https://github.com/${DEFAULT_REPO}/releases/tag/${tag}`,
  };
}

function describeVerification(context: Context): Description {
  const { promotion, state } = context;
  const { run, jobs } = context.verify;
  if (state === "bypassed")
    return {
      status: "skipped",
      detail: "bypassed: the promotion gate was off",
    };
  if (!run)
    return {
      status: promotion ? "success" : absent(context),
      detail: "no verify-candidate run found",
    };
  const exempt =
    statusOf(jobs, "tier-3") === "skipped" &&
    statusOf(jobs, "evidence") === "success";
  const summary = jobs.map(({ name, status }) => `${name}: ${status}`);
  if (exempt) summary.unshift("docs-only exemption");

  return { status: run.status, detail: summary.join(", "), run };
}

function describePromotion(context: Context): Description {
  const { promotion, promoteRun: run, tag, latest, state } = context;
  const status = run?.status ?? (promotion ? "success" : absent(context));
  const details: Partial<Record<ReleaseState, string>> = {
    promoted: `promoted${tag === latest ? " / latest" : ""}${promotion ? ` (${promotion.route})` : ""}`,
    bypassed: "bypassed",
    held: "held",
  };

  return { status, detail: details[state] ?? status, run };
}

function describeArtifacts(context: Context): Description {
  const { verify, viewerRun } = context;
  const ended = verify.run && !isActive(verify.run);
  const status =
    statusOf(verify.jobs, "persist-viewer") ??
    (ended ? "skipped" : absent(context));

  return {
    status,
    detail: `${viewerRun ?? "no sandbox artifacts"}, persist-viewer: ${status}`,
    url: viewerUrl(context),
  };
}

const STAGES = {
  release: describeRelease,
  "build-binaries": describeBuild,
  publish: describePublish,
  "verify-candidate": describeVerification,
  "promote-release": describePromotion,
  artifacts: describeArtifacts,
};

function snapshot(
  github: Reader,
  query: Partial<ReleaseQuery>,
  now: number,
): ReleaseStatus {
  const world = readWorld(github);
  const evidence = correlate(github, world, {
    ...query,
    tag: query.tag ?? resolveTag(world),
  });
  const decision = decide(evidence, now);
  const context = { ...evidence, ...decision };
  const held = new Set(world.held);
  if (decision.state === "held") held.add(evidence.tag);

  return {
    tag: evidence.tag,
    ...decision,
    held_prereleases: [...held].sort((a, b) => compareTags(b, a)),
    latest_tag: world.latest,
    updated_at: new Date(now).toISOString(),
    stages: Object.entries(STAGES).map(([name, describe]) => {
      const { status, detail, run = null, job = null, url } = describe(context);

      return {
        name,
        status,
        detail,
        url: url ?? run?.url ?? null,
        duration_ms: stageDuration(run, job, now),
      };
    }),
    artifacts_url: viewerUrl(evidence),
  };
}

export interface TrackOptions extends Partial<ReleaseQuery> {
  json: boolean;
  watch: boolean;
  intervalMs: number;
  timeoutMs: number;
}

/** Sleeps until the next poll. Returns false once the deadline has passed. */
async function pause(host: StatusHost, deadline: number, intervalMs: number) {
  const remaining = deadline - host.now();
  if (remaining > 0) await host.sleep(Math.min(intervalMs, remaining));

  return host.now() < deadline;
}

async function track(
  options: TrackOptions,
  host: StatusHost,
): Promise<0 | 1 | 2> {
  const { json, watch, intervalMs, timeoutMs } = options;
  const github = githubReader(host.cmd);
  const deadline = host.now() + timeoutMs;
  const print = createStatusPrinter(host, { json, watch });
  let query: Partial<ReleaseQuery> = options;
  for (;;) {
    const status = snapshot(github, query, host.now());
    query = { ...query, tag: status.tag };
    const done = !watch || status.state !== "in_progress";
    print(status);
    if (!done && (await pause(host, deadline, intervalMs))) continue;
    if (json) host.out(JSON.stringify(status, null, 2));
    if (done) return ["held", "failed"].includes(status.state) ? 1 : 0;
    throw new Error(`Timed out after ${timeoutMs} ms: ${status.reason}`);
  }
}

/** Tracks one release and turns every error into exit status 2. */
export async function trackRelease(
  options: () => TrackOptions,
  host: StatusHost,
): Promise<0 | 1 | 2> {
  try {
    return await track(options(), host);
  } catch (error) {
    host.err(errorMessage(error));

    return 2;
  }
}

function parseOptions(args: string[]): TrackOptions {
  const { values, positionals } = parseArgs({
    args,
    allowPositionals: true,
    options: {
      json: { type: "boolean", default: false },
      watch: { type: "boolean", default: false },
      ...TIMER_OPTIONS,
    },
  });
  const [tag, ...extra] = positionals;
  assert.ok(extra.length === 0, "Expected at most one tag");
  assert.ok(
    tag === undefined || TAG_RE.test(tag),
    `Invalid tag ${tag}: expected vX.Y.Z`,
  );

  const { json, watch } = values;

  return { tag, json, watch, ...parseTimers(values) };
}

export const releaseStatus = (args: string[], host: StatusHost = LIVE_HOST) =>
  trackRelease(() => parseOptions(args), host);

if (import.meta.main)
  process.exitCode = await releaseStatus(process.argv.slice(2));
