import { jsonRecord } from "./distribution/json.ts";
import {
  api,
  gh,
  redact,
  type Mirror,
  type MirrorEvent,
  type RELEASE_WORKFLOW,
} from "./mirror-ci-lib.ts";
import { GIT_SHA_RE } from "./packaging/github-api.ts";
import { matching, positiveInteger } from "./packaging/json-fields.ts";
import type { Fields } from "./packaging/json-fields.ts";

/** The `run-name` that build-binaries.yml gives the build of one tag. */
export const mirrorBuildTitle = (tag: string) => `Build Native Binaries ${tag}`;

/** A run on a known commit, or a titled dispatch whose commit is known only once it exists. */
type ExpectedRun =
  | { workflow: "ci.yml"; event: MirrorEvent; sha: string }
  | {
      workflow: typeof RELEASE_WORKFLOW;
      event: "workflow_dispatch";
      branch: string;
      title: string;
      sha?: string;
    };

interface VerifiedRun {
  id: number;
  attempt: number;
  headSha: string;
}

export interface PollOptions {
  intervalMs: number;
  startupMs: number;
  timeoutMs: number;
  maxConsecutiveErrors?: number;
}

/** Receives a completed run and its jobs before the verdict. It must not throw. */
export type RunObserver = (run: Fields, jobs: Fields[]) => void;

type RunOptions = PollOptions & {
  ref: string;
  fields?: string[];
  jobs: string[];
  observe?: RunObserver | undefined;
};

export function apiList(
  mirror: Mirror,
  path: string,
  key: string,
): Record<string, unknown>[] {
  const list = api(mirror, path)[key];
  if (!Array.isArray(list)) throw new Error(`Expected GitHub API array ${key}`);

  return list.map(jsonRecord);
}

function hasIdentity(run: Record<string, unknown>, expected: ExpectedRun) {
  const isExpectedSource =
    expected.workflow === "ci.yml"
      ? run.head_sha === expected.sha
      : run.head_branch === expected.branch &&
        run.display_title === expected.title &&
        (expected.sha === undefined || run.head_sha === expected.sha);

  return (
    isExpectedSource &&
    run.event === expected.event &&
    run.path === `.github/workflows/${expected.workflow}`
  );
}

function matchingRuns(mirror: Mirror, expected: ExpectedRun) {
  const { workflow, event } = expected;
  const source =
    expected.workflow === "ci.yml"
      ? `head_sha=${expected.sha}`
      : `branch=${expected.branch}`;
  const path = `actions/workflows/${workflow}/runs?${source}&event=${event}&per_page=20`;

  return apiList(mirror, path, "workflow_runs").filter((run) =>
    hasIdentity(run, expected),
  );
}

function runId(run: Record<string, unknown>): number {
  if (typeof run.id !== "number" || !Number.isSafeInteger(run.id) || run.id < 1)
    throw new Error("Invalid workflow run ID from GitHub");

  return run.id;
}

function safeError(mirror: Mirror, error: unknown): Error {
  const original = error instanceof Error ? error : new Error(String(error));
  const message = redact(mirror, original.message).replace(/[\r\n]+/g, " ");

  return message === original.message ? original : new Error(message);
}

async function poll<T>(
  mirror: Mirror,
  options: Pick<
    PollOptions,
    "intervalMs" | "timeoutMs" | "maxConsecutiveErrors"
  > & { label: string },
  read: () => T | undefined,
): Promise<T> {
  const { now, sleep, warn } = mirror.runtime;
  const { intervalMs, timeoutMs, label, maxConsecutiveErrors = 5 } = options;
  const deadline = now() + timeoutMs;
  let consecutiveErrors = 0;
  for (;;) {
    let readError: Error | undefined;
    try {
      const result = read();
      if (result !== undefined) return result;
      consecutiveErrors = 0;
    } catch (error) {
      readError = safeError(mirror, error);
      consecutiveErrors++;
      if (consecutiveErrors > maxConsecutiveErrors) throw readError;
    }
    const remaining = deadline - now();
    if (remaining <= 0)
      throw readError ?? new Error(`Timed out waiting for ${label}`);
    const wait = Math.min(intervalMs, remaining);
    if (!readError) {
      await sleep(wait);
      continue;
    }
    warn(`Retrying ${label}: ${readError.message}`);
    await sleep(wait);
    if (now() >= deadline) throw readError;
  }
}

async function discoverRun(
  mirror: Mirror,
  expected: ExpectedRun,
  options: RunOptions,
) {
  const runs = () => matchingRuns(mirror, expected);

  const previous = new Set<number>();
  const startup = { ...options, timeoutMs: options.startupMs };
  if (expected.event === "workflow_dispatch") {
    const before = await poll(
      mirror,
      { ...startup, label: `existing ${expected.workflow} runs` },
      runs,
    );
    for (const run of before) previous.add(runId(run));
    gh(
      mirror,
      "workflow",
      "run",
      expected.workflow,
      "--repo",
      mirror.repo,
      "--ref",
      options.ref,
      ...(options.fields ?? []),
    );
  }
  const maxPreviousId = Math.max(0, ...previous);

  return poll(
    mirror,
    {
      ...startup,
      label: `${expected.workflow} ${expected.event} run for ${expected.workflow === "ci.yml" ? expected.sha : expected.title}`,
    },
    () =>
      runs().find((run) => {
        const id = runId(run);

        return id > maxPreviousId && !previous.has(id);
      }),
  );
}

function completedRun(mirror: Mirror, id: number, expected: ExpectedRun) {
  const run = api(mirror, `actions/runs/${id}`);
  if (run.id !== id || !hasIdentity(run, expected))
    throw new Error(`Unexpected identity for mirror run ${id}`);

  return run.status === "completed" ? run : undefined;
}

function logText(value: unknown): string {
  return typeof value === "string" ? value.replace(/[\r\n]/g, " ") : "unknown";
}

async function verifyJobs(
  mirror: Mirror,
  run: Record<string, unknown>,
  options: RunOptions,
): Promise<VerifiedRun> {
  const id = runId(run);
  const attempt = positiveInteger(run, "run_attempt");
  mirror.runtime.log(`Public workflow run: ${logText(run.html_url)}`);
  const jobs = await poll(
    mirror,
    {
      ...options,
      timeoutMs: options.startupMs,
      label: `jobs for mirror run ${id}`,
    },
    () =>
      apiList(
        mirror,
        `actions/runs/${id}/attempts/${attempt}/jobs?per_page=100`,
        "jobs",
      ),
  );
  for (const job of jobs)
    mirror.runtime.log(
      `Job ${logText(job.name)}: ${logText(job.status)} / ${logText(job.conclusion)}`,
    );
  options.observe?.(run, jobs);
  const missing = options.jobs.filter(
    (name) =>
      !jobs.some(
        (job) =>
          job.name === name &&
          job.status === "completed" &&
          job.conclusion === "success",
      ),
  );
  if (run.conclusion !== "success" || missing.length > 0)
    throw new Error(
      `Mirror run ${id} concluded ${logText(run.conclusion)}; jobs without success: ${missing.join(", ") || "none"}`,
    );

  return { id, attempt, headSha: matching(run, "head_sha", GIT_SHA_RE) };
}

export async function verifyMirrorRun(
  mirror: Mirror,
  expected: ExpectedRun,
  options: RunOptions,
): Promise<VerifiedRun> {
  const initial = await discoverRun(mirror, expected, options);
  const id = runId(initial);
  const bound = { ...expected, sha: matching(initial, "head_sha", GIT_SHA_RE) };
  const finished =
    initial.status === "completed"
      ? initial
      : await poll(
          mirror,
          { ...options, label: `completion of mirror run ${id}` },
          () => completedRun(mirror, id, bound),
        );

  return verifyJobs(mirror, finished, options);
}
