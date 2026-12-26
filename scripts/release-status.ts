import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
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
import { run as runCommand, type Command } from "./release.ts";

const ARTIFACTS_URL = "https://foreman-artifacts.vulcancode.dev";
const AUTHORIZATION_MS = 48 * 60 * 60_000;
/** How long the next workflow may take to appear before the release counts as stopped. */
const HANDOFF_MS = 10 * 60_000;
const MAX_TIMER_MS = 2 ** 31 - 1;

export type ReleaseState =
  "in_progress" | "promoted" | "bypassed" | "held" | "failed";

export interface Stage {
  name: string;
  status: StageStatus;
  detail: string;
  url: string | null;
  duration_ms: number | null;
}

export interface ReleaseStatus {
  tag: string;
  state: ReleaseState;
  reason: string;
  held_prereleases: string[];
  latest_tag: string | null;
  updated_at: string;
  stages: Stage[];
  artifacts_url: string;
}

export interface StatusHost {
  cmd: Command;
  now: () => number;
  sleep: (ms: number) => Promise<unknown>;
  out: (line: string) => void;
  err: (line: string) => void;
}

export const LIVE_HOST: StatusHost = {
  cmd: runCommand,
  now: Date.now,
  sleep: (ms) => delay(ms),
  out: console.log,
  err: console.error,
};

type Verdict = Pick<ReleaseStatus, "state" | "reason">;

const verdict = (state: ReleaseState, reason: string): Verdict => ({
  state,
  reason,
});

function unverifiedVerdict(
  { publication: { run } }: Evidence,
  candidate: CandidatePublicationRecord,
  now: number,
): Verdict {
  const requested = Math.max(
    Date.parse(candidate.published_at),
    Date.parse(candidate.expires_at) - AUTHORIZATION_MS,
  );
  if (run?.status === "failed" && run.updated > requested)
    return verdict("failed", "publishing workflow failed after publication");

  return isActive(run) || now - requested < HANDOFF_MS
    ? verdict("in_progress", "waiting for verify-candidate to start")
    : verdict("held", "no verify-candidate run found for this request");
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

function decide(evidence: Evidence, now: number): Verdict {
  const { candidate, draft, release } = evidence;
  if (candidate?.status === "promoted")
    return verdict("promoted", "promotion recorded");
  if (candidate?.status === "bypassed_latest")
    return verdict("bypassed", "published with the promotion gate off");
  if (candidate) return heldVerdict(evidence, candidate, now);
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
  const current = publication.jobs.filter(
    ({ status }) => status === run.status && status !== "success",
  );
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

function publishJobStatus(
  { run, jobs }: Evidence["publication"],
  state: ReleaseState,
): StageStatus {
  const job = jobs.find(({ name }) => /\bpublish$/.test(name));

  return job?.status ?? (state === "failed" && !run ? "failed" : "waiting");
}

function describePublish(context: Context): Description {
  const { candidate, draft, release, tag, state, publication } = context;
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  const total = native.length + distribution.length;
  const pending = publishJobStatus(publication, state);
  const recorded = draft ? [draft.status] : [];
  const label = publicationLabel(context);
  if (!release)
    return {
      status: candidate ? "success" : pending,
      detail: [label, ...recorded].join(", "),
    };
  const published = !release.draft && !draft;
  const assets = `${release.assets.length}/${total} assets`;
  const mutability = release.immutable ? "immutable" : "mutable";

  return {
    status: published ? "success" : pending,
    detail: [assets, label, mutability, ...recorded].join(", "),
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
      const { status, detail, run = null, url } = describe(context);
      const end = run && isActive(run) ? now : run?.updated;

      return {
        name,
        status,
        detail,
        url: url ?? run?.url ?? null,
        duration_ms: run && end ? end - run.started : null,
      };
    }),
    artifacts_url: viewerUrl(evidence),
  };
}

function duration(ms: number | null): string {
  if (ms === null) return "";
  const seconds = Math.max(0, Math.round(ms / 1000));

  return ` (${Math.floor(seconds / 60)}m${String(seconds % 60).padStart(2, "0")}s)`;
}

function render(status: ReleaseStatus, timed = true): string {
  const { tag, state, reason, held_prereleases: held, latest_tag } = status;

  return [
    `${tag}: ${state} (${reason}); latest is ${latest_tag ?? "none"}`,
    ...status.stages.flatMap((entry) => [
      `  ${entry.name.padEnd(17)}${entry.status.padEnd(12)}${entry.detail}${duration(timed ? entry.duration_ms : null)}`,
      ...(entry.url ? [`  ${" ".repeat(17)}${entry.url}`] : []),
    ]),
    ...(held.length ? [`Warning: held prereleases: ${held.join(", ")}`] : []),
  ].join("\n");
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
  let query: Partial<ReleaseQuery> = options;
  let printed = "";
  for (;;) {
    const status = snapshot(github, query, host.now());
    query = { ...query, tag: status.tag };
    const done = !watch || status.state !== "in_progress";
    const key = render(status, false);
    if (!json && key !== printed) host.out(render(status));
    printed = key;
    if (!done && (await pause(host, deadline, intervalMs))) continue;
    if (json) host.out(JSON.stringify(status, null, 2));
    if (done) return ["held", "failed"].includes(status.state) ? 1 : 0;
    throw new Error(`Timed out after ${timeoutMs} ms: ${status.reason}`);
  }
}

export const errorMessage = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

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

export const TIMER_OPTIONS = {
  "interval-ms": { type: "string", default: "15000" },
  "timeout-ms": { type: "string", default: String(45 * 60_000) },
} as const;

export function parseTimers(
  values: Record<keyof typeof TIMER_OPTIONS, string>,
): Pick<TrackOptions, "intervalMs" | "timeoutMs"> {
  const read = (key: keyof typeof TIMER_OPTIONS) => {
    const value = values[key];
    assert.ok(
      /^[1-9]\d*$/.test(value) && Number(value) <= MAX_TIMER_MS,
      `--${key} must be a positive integer up to ${MAX_TIMER_MS}`,
    );

    return Number(value);
  };

  return { intervalMs: read("interval-ms"), timeoutMs: read("timeout-ms") };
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
