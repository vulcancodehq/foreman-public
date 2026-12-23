import { jsonRecord } from "./distribution/json.ts";
import {
  api,
  gh,
  redact,
  type Mirror,
  type MirrorEvent,
  type RELEASE_WORKFLOW,
} from "./mirror-ci-lib.ts";
import { positiveInteger } from "./packaging/json-fields.ts";

interface ExpectedRun {
  workflow: "ci.yml" | typeof RELEASE_WORKFLOW;
  sha: string;
  event: MirrorEvent;
}

export interface PollOptions {
  intervalMs: number;
  startupMs: number;
  timeoutMs: number;
  maxConsecutiveErrors?: number;
}

type RunOptions = PollOptions & {
  ref: string;
  fields?: string[];
  jobs: string[];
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
  return (
    run.head_sha === expected.sha &&
    run.event === expected.event &&
    run.path === `.github/workflows/${expected.workflow}`
  );
}

function matchingRuns(mirror: Mirror, expected: ExpectedRun) {
  const { workflow, sha, event } = expected;
  const path = `actions/workflows/${workflow}/runs?head_sha=${sha}&event=${event}&per_page=20`;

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
      label: `${expected.workflow} ${expected.event} run for ${expected.sha}`,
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
): Promise<{ id: number; attempt: number }> {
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

  return { id, attempt };
}

export async function verifyMirrorRun(
  mirror: Mirror,
  expected: ExpectedRun,
  options: RunOptions,
): Promise<{ id: number; attempt: number }> {
  const initial = await discoverRun(mirror, expected, options);
  const id = runId(initial);
  const finished =
    initial.status === "completed"
      ? initial
      : await poll(
          mirror,
          { ...options, label: `completion of mirror run ${id}` },
          () => completedRun(mirror, id, expected),
        );

  return verifyJobs(mirror, finished, options);
}
