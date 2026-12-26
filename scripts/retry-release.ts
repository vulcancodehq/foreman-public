import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { parseArgs } from "node:util";
import { TAG_RE } from "./packaging/release-records.ts";
import { REPOSITORY, ROOT } from "./release.ts";
import {
  correlate,
  githubReader,
  isActive,
  isAmbiguousBinariesRun,
  isSupersededHold,
  matchesBinariesTag,
  readWorld,
  type Run,
} from "./release-pipeline.ts";
import {
  errorMessage,
  LIVE_HOST,
  parseTimers,
  TIMER_OPTIONS,
  trackRelease,
  type StatusHost,
} from "./release-status.ts";

class RefusalError extends Error {}

function refuse(condition: unknown, message: string): asserts condition {
  if (!condition) throw new RefusalError(message);
}

interface RetryOptions {
  tag?: string | undefined;
  dryRun: boolean;
  watch: boolean;
  timers: ReturnType<typeof parseTimers>;
}

function parseRetry(args: string[]): RetryOptions {
  const { values, positionals } = parseArgs({
    args,
    allowPositionals: true,
    options: {
      "dry-run": { type: "boolean", default: false },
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
  assert.ok(
    !(values.watch && values["dry-run"]),
    "--watch cannot be combined with --dry-run",
  );

  return {
    tag,
    dryRun: values["dry-run"],
    watch: values.watch,
    timers: parseTimers(values),
  };
}

function selectHeldTarget(
  github: ReturnType<typeof githubReader>,
  requested: string | undefined,
  binariesRuns: Run[],
) {
  const world = readWorld(github);
  const tag = requested ?? world.held[0];
  refuse(tag, "No held prerelease found");
  const recorded = world.records.candidate(tag);
  refuse(recorded, `${tag} has no candidate publication record`);
  const { candidate, release, publication, verify, promoteRun } = correlate(
    github,
    world,
    { tag },
  );
  refuse(candidate, `${tag} has no candidate publication record`);
  refuse(
    candidate.tag === tag,
    `Candidate record tag ${candidate.tag} does not match ${tag}`,
  );
  refuse(
    candidate.status === "held_prerelease",
    `${tag} is ${candidate.status}, not a held prerelease`,
  );
  refuse(
    !isSupersededHold(world, tag),
    `${tag} is superseded by ${world.latest}`,
  );
  refuse(
    release?.tag === tag && !release.draft && release.prerelease,
    `${tag} is not a published prerelease on GitHub`,
  );
  const activeBinaries = binariesRuns.some(
    (run) =>
      isActive(run) &&
      (matchesBinariesTag(run, tag) || isAmbiguousBinariesRun(run)),
  );
  const active =
    activeBinaries || [publication.run, verify.run, promoteRun].some(isActive);
  refuse(
    !active,
    `${tag} already has an active workflow; track it with pnpm release:status ${tag} --watch`,
  );

  return { tag, requestId: candidate.request_id };
}

function dispatchArgs(tag: string, requestId: string, retryId: string) {
  return [
    "workflow",
    "run",
    "release-binaries.yml",
    "--repo",
    REPOSITORY,
    "--ref",
    "main",
    "-f",
    `tag=${tag}`,
    "-f",
    "reauthorize_only=true",
    "-f",
    `expected_request_id=${requestId}`,
    "-f",
    `retry_id=${retryId}`,
  ];
}

function retrySummary({
  tag,
  requestId,
  dispatch,
  dryRun,
}: {
  tag: string;
  requestId: string;
  dispatch: string[];
  dryRun: boolean;
}) {
  const action = dryRun
    ? [`Dry run; would execute: gh ${dispatch.join(" ")}`]
    : [
        `Dispatched release-binaries.yml (reauthorize_only): https://github.com/${REPOSITORY}/actions/workflows/release-binaries.yml`,
        `Watch it with: pnpm release:status ${tag} --watch`,
      ];

  return [
    `Tag: ${tag}`,
    `Previous request ID: ${requestId}`,
    "",
    ...action,
  ].join("\n");
}

/** Renews a held prerelease's request ID and dispatches verification without rebuilding. */
export async function retryRelease(
  args: string[],
  cwd: string = ROOT,
  host: StatusHost = LIVE_HOST,
): Promise<0 | 1 | 2> {
  try {
    const { tag: requested, dryRun, watch, timers } = parseRetry(args);
    const retryId = host.uuid?.() ?? randomUUID();
    const github = githubReader(host.cmd);
    const binariesRuns = github.runs(
      REPOSITORY,
      "release-binaries.yml",
      "&branch=main",
    );
    const { tag, requestId } = selectHeldTarget(
      github,
      requested,
      binariesRuns,
    );
    const dispatch = dispatchArgs(tag, requestId, retryId);
    if (!dryRun) host.cmd("gh", dispatch, cwd);
    host.out(retrySummary({ tag, requestId, dispatch, dryRun }));
    if (!watch) return 0;

    return await trackRelease(
      () => ({
        tag,
        afterRequestId: requestId,
        afterBinariesRunId: binariesRuns[0]?.id ?? 0,
        retryId,
        json: false,
        watch: true,
        ...timers,
      }),
      host,
    );
  } catch (error) {
    host.err(errorMessage(error));

    return error instanceof RefusalError ? 1 : 2;
  }
}

if (import.meta.main)
  process.exitCode = await retryRelease(process.argv.slice(2));
