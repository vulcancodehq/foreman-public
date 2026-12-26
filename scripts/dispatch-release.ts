import assert from "node:assert/strict";
import { parseArgs } from "node:util";
import { GIT_SHA_RE, readGitHub } from "./packaging/github-api.ts";
import { positiveInteger, rows, type Fields } from "./packaging/json-fields.ts";
import {
  lastRelease,
  planRelease,
  REPOSITORY,
  ROOT,
  run as runCommand,
  type Command,
} from "./release.ts";
import { githubReader } from "./release-pipeline.ts";
import {
  errorMessage,
  LIVE_HOST,
  parseTimers,
  TIMER_OPTIONS,
  trackRelease,
  type StatusHost,
} from "./release-status.ts";

const PAGE_SIZE = 100;
const CI_WORKFLOW = ".github/workflows/ci.yml";
const CI_EVENTS: readonly unknown[] = ["push", "workflow_dispatch"];
const RUNS_JQ =
  "{workflow_runs: [.workflow_runs[] | {id, path, event, head_sha, head_branch, status, conclusion}]}";
const JOBS_JQ = "{jobs: [.jobs[] | {name, status, conclusion}]}";

interface CiRequirement {
  sha: string;
  allowFallback: boolean;
}

interface Listing {
  path: string;
  key: string;
  jq: string;
}

export interface Host {
  cwd: string;
  cmd: Command;
}

function listAll(cmd: Command, { path, key, jq }: Listing): Fields[] {
  const all: Fields[] = [];
  for (let page = 1; ; page += 1) {
    const query = `per_page=${PAGE_SIZE}&page=${page}`;
    const separator = path.includes("?") ? "&" : "?";
    const batch = rows(readGitHub(cmd, `${path}${separator}${query}`, jq), key);
    all.push(...batch);
    if (batch.length < PAGE_SIZE) return all;
  }
}

const concluded = (entry: Fields, conclusion: "success" | "skipped") =>
  entry.status === "completed" && entry.conclusion === conclusion;

const outcome = ({ status, conclusion }: Fields) =>
  `status ${JSON.stringify(status)}, conclusion ${JSON.stringify(conclusion)}`;

function runRefusal(run: Fields, sha: string): string | null {
  if (
    run.path !== CI_WORKFLOW ||
    run.head_sha !== sha ||
    run.head_branch !== "main" ||
    !CI_EVENTS.includes(run.event)
  )
    return "is not a main CI run for this commit";

  return concluded(run, "success") ? null : `has ${outcome(run)}`;
}

function jobsRefusal(jobs: Fields[], allowFallback: boolean): string | null {
  const unfinished = jobs.filter(
    (job) => !concluded(job, "success") && !concluded(job, "skipped"),
  );
  if (unfinished.length)
    return `has ${unfinished.map((job) => `${JSON.stringify(job.name)} with ${outcome(job)}`).join("; ")}`;

  const named = (name: string) => jobs.filter((job) => job.name === name);

  const onlyJob = (name: string, conclusion: "success" | "skipped") => {
    const [job, ...duplicates] = named(name);

    return (
      job !== undefined && duplicates.length === 0 && concluded(job, conclusion)
    );
  };

  const required =
    allowFallback && onlyJob("mirror-ci", "skipped")
      ? ["check", "changes", "repo-checks"]
      : ["check", "mirror-ci"];
  const unmet = required.filter((name) => !onlyJob(name, "success"));

  return unmet.length
    ? `needs exactly one successful job for each of: ${unmet.map((name) => `${name} (found ${named(name).map(outcome).join("; ") || "none"})`).join(", ")}`
    : null;
}

/** Returns the ID of a main CI run that fully validated the commit, or throws. */
export function verifyCiPassedForCommit(
  cmd: Command,
  { sha, allowFallback }: CiRequirement,
): number {
  assert.match(
    sha,
    GIT_SHA_RE,
    "The commit must be a 40-character lowercase hex SHA",
  );
  const runs = listAll(cmd, {
    path: `actions/workflows/ci.yml/runs?head_sha=${sha}&branch=main`,
    key: "workflow_runs",
    jq: RUNS_JQ,
  });
  const refusals: string[] = [];
  for (const run of runs) {
    const id = positiveInteger(run, "id");
    const refusal =
      runRefusal(run, sha) ??
      jobsRefusal(
        listAll(cmd, {
          path: `actions/runs/${id}/jobs`,
          key: "jobs",
          jq: JOBS_JQ,
        }),
        allowFallback,
      );
    if (refusal === null) return id;
    refusals.push(`run ${id} ${refusal}`);
  }
  throw new Error(
    `No passing main CI run for ${sha}: ${refusals.join("; ") || "no runs found"}`,
  );
}

function mainTip({ cwd, cmd }: Host): string {
  cmd("git", ["fetch", "origin", "main", "--tags"], cwd);

  return cmd("git", ["rev-parse", "origin/main"], cwd).trim();
}

function assertMainTip(sha: string, tip: string): void {
  assert.ok(
    sha === tip,
    `release.yml only cuts from origin/main (${tip}), not ${sha}`,
  );
}

/** Refuses a dispatched release unless its commit is the CI-verified main tip. */
export function verifyServerReleaseGate(
  env: NodeJS.ProcessEnv,
  host: Host,
): string {
  assert.ok(env.GITHUB_REPOSITORY === REPOSITORY, "Wrong GITHUB_REPOSITORY");
  assert.ok(env.GITHUB_REF === "refs/heads/main", "Wrong GITHUB_REF");
  assert.ok(
    env.GITHUB_EVENT_NAME === "workflow_dispatch",
    "Wrong GITHUB_EVENT_NAME",
  );
  const sha = env.COMMIT_SHA ?? "";
  assert.match(
    sha,
    GIT_SHA_RE,
    "commit_sha must be a 40-character lowercase hex SHA",
  );
  assert.ok(
    sha === env.GITHUB_SHA,
    `commit_sha ${sha} is not the dispatched commit ${env.GITHUB_SHA}`,
  );
  assertMainTip(sha, mainTip(host));
  const id = verifyCiPassedForCommit(host.cmd, {
    sha,
    allowFallback: env.ALLOW_FALLBACK_RELEASE === "true",
  });

  return `Verified ${sha} with CI run ${id}`;
}

function resolveCommit(ref: string, { cwd, cmd }: Host): string {
  const sha = cmd(
    "git",
    ["rev-parse", "--verify", "--end-of-options", `${ref}^{commit}`],
    cwd,
  ).trim();
  assert.match(sha, GIT_SHA_RE, `${ref} is not a commit`);

  return sha;
}

interface CutOptions {
  ref?: string | undefined;
  dryRun: boolean;
  localFallback: boolean;
  allowFallback: boolean;
}

function cutRelease(
  { ref, dryRun, localFallback, allowFallback }: CutOptions,
  host: Host,
) {
  const { cwd, cmd } = host;
  const tip = mainTip(host);
  const sha = ref === undefined ? tip : resolveCommit(ref, host);
  assertMainTip(sha, tip);
  const plan = planRelease(cwd, sha, undefined, cmd);
  if (!plan)
    throw new Error(
      `No unreleased source changes since ${lastRelease(cwd, sha, cmd)}`,
    );
  const runId = verifyCiPassedForCommit(cmd, { sha, allowFallback });
  const dispatch = [
    "workflow",
    "run",
    "release.yml",
    "--repo",
    REPOSITORY,
    "--ref",
    "main",
    "-f",
    `commit_sha=${sha}`,
    ...(localFallback ? ["-f", "local_fallback=true"] : []),
    ...(allowFallback ? ["-f", "allow_fallback_release=true"] : []),
  ];
  if (!dryRun) cmd("gh", dispatch, cwd);

  const summary = [
    `Tag: ${plan.tag}`,
    `Version: ${plan.version}`,
    `Type: ${plan.type}`,
    `Source commit: ${plan.sourceCommit}`,
    `CI run: ${runId}`,
    `Changed source files: ${plan.files.length}`,
    `Local fallback: ${localFallback}`,
    `Allow fallback release: ${allowFallback}`,
    "",
    ...(dryRun
      ? [`Dry run; would execute: gh ${dispatch.join(" ")}`]
      : [
          `Dispatched release.yml: https://github.com/${REPOSITORY}/actions/workflows/release.yml`,
          `Watch it with: gh run list --repo ${REPOSITORY} --workflow release.yml`,
        ]),
  ].join("\n");

  return { tag: plan.tag, summary };
}

function parseCut(args: string[]) {
  const { values, positionals } = parseArgs({
    args,
    allowPositionals: true,
    options: {
      "dry-run": { type: "boolean", default: false },
      "local-fallback": { type: "boolean", default: false },
      "allow-fallback-release": { type: "boolean", default: false },
      watch: { type: "boolean", default: false },
      ...TIMER_OPTIONS,
    },
  });
  const [ref, ...extra] = positionals;
  assert.ok(extra.length === 0, "Expected at most one commit");
  assert.ok(
    !(values.watch && values["dry-run"]),
    "--watch cannot be combined with --dry-run",
  );

  return {
    ref,
    dryRun: values["dry-run"],
    localFallback: values["local-fallback"],
    allowFallback: values["allow-fallback-release"],
    timers: parseTimers(values),
  };
}

export function dispatchRelease(
  args: string[],
  env: NodeJS.ProcessEnv = process.env,
  host: Host = { cwd: ROOT, cmd: runCommand },
): string {
  if (args.includes("--verify-server")) {
    assert.ok(args.length === 1, "--verify-server takes no other arguments");

    return verifyServerReleaseGate(env, host);
  }

  return cutRelease(parseCut(args), host).summary;
}

/** Dispatches a release, then tracks it to a terminal state. */
export async function cutAndWatch(
  args: string[],
  cwd: string,
  host: StatusHost,
): Promise<0 | 1 | 2> {
  let refusal: 1 | 2 = 2;
  try {
    const { timers, ...cut } = parseCut(args);
    refusal = 1;
    const [newest] = githubReader(host.cmd).runs(REPOSITORY, "release.yml");
    const { tag, summary } = cutRelease(cut, { cwd, cmd: host.cmd });
    host.out(summary);
    const afterRunId = newest?.id ?? 0;

    return await trackRelease(
      () => ({ tag, afterRunId, json: false, watch: true, ...timers }),
      host,
    );
  } catch (error) {
    host.err(errorMessage(error));

    return refusal;
  }
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  if (args.includes("--watch") && !args.includes("--verify-server"))
    process.exitCode = await cutAndWatch(args, ROOT, LIVE_HOST);
  else
    try {
      console.log(dispatchRelease(args));
    } catch (error) {
      console.error(errorMessage(error));
      process.exitCode = 1;
    }
}
