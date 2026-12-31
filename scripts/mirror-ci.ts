import { appendFileSync, writeFileSync } from "node:fs";
import { parseArgs } from "node:util";
import {
  cloneMain,
  commitSnapshot,
  git,
  hasStagedChanges,
  pushTag,
  RELEASE_WORKFLOW,
  remoteGit,
  stageSnapshot,
  systemRuntime,
  withMirrorCheckout,
  type Mirror,
  type MirrorCheckout,
  type MirrorEvent,
  type MirrorRuntime,
} from "./mirror-ci-lib.ts";
import { ciReporter, downloadBuild } from "./mirror-ci-download.ts";
import type { ExpectedBuild } from "./mirror-ci-download.ts";
import {
  mirrorBuildTitle,
  verifyMirrorRun,
  type PollOptions,
} from "./mirror-ci-poll.ts";
import { GIT_SHA_RE } from "./packaging/github-api.ts";
import { RELEASE_TARGETS } from "./packaging/homebrew.ts";

const DEFAULT_REPO = "vulcancodehq/foreman-public";
const CI_JOBS = ["check", "macos-e2e-summary"];
const repoOption = { "mirror-repo": { type: "string" } } as const;
const tagOption = { tag: { type: "string" } } as const;
const buildOptions = {
  ...tagOption,
  "run-id": { type: "string" },
  "expected-attempt": { type: "string" },
  "expected-sha": { type: "string" },
  "expected-run-sha": { type: "string" },
  "expected-tree": { type: "string" },
  "expected-event": { type: "string" },
} as const;
const waitOptions = {
  "timeout-secs": { type: "string" },
  "poll-interval-secs": { type: "string" },
  "startup-timeout-secs": { type: "string" },
} as const;

function validated(
  value: string | undefined,
  pattern: RegExp,
  name: string,
): string {
  if (value === undefined || !pattern.test(value))
    throw new Error(`Invalid or missing ${name}`);

  return value;
}

function eventName(value: string | undefined): MirrorEvent {
  if (value !== "push" && value !== "workflow_dispatch")
    throw new Error("Expected event push or workflow_dispatch");

  return value;
}

function seconds(
  value: string | undefined,
  fallback: number,
  flag: string,
): number {
  if (value === undefined) return fallback * 1000;
  const ms = Number(validated(value, /^[0-9]+$/, `--${flag}`)) * 1000;
  if (ms < 1 || ms > 2_147_483_647) throw new Error(`Out of range --${flag}`);

  return ms;
}

function pollOptions(
  values: Partial<Record<keyof typeof waitOptions, string>>,
): PollOptions {
  return {
    intervalMs: seconds(values["poll-interval-secs"], 5, "poll-interval-secs"),
    startupMs: seconds(
      values["startup-timeout-secs"],
      180,
      "startup-timeout-secs",
    ),
    timeoutMs: seconds(values["timeout-secs"], 3300, "timeout-secs"),
  };
}

function mirrorContext(
  options: { repo?: string; tokenName: "MIRROR_PUSH_TOKEN" | "GH_TOKEN" },
  env: NodeJS.ProcessEnv,
  runtime: MirrorRuntime,
): Mirror {
  const repo = validated(
    options.repo ?? DEFAULT_REPO,
    /^[A-Za-z0-9][A-Za-z0-9_.-]*\/[A-Za-z0-9][A-Za-z0-9_.-]*$/,
    "--mirror-repo",
  );
  const token = env[options.tokenName];
  if (!token) throw new Error(`${options.tokenName} is required`);
  const childEnv = { ...env };
  delete childEnv.MIRROR_PUSH_TOKEN;
  delete childEnv.GH_TOKEN;
  const secrets = [env.MIRROR_PUSH_TOKEN, env.GH_TOKEN]
    .filter((value): value is string => Boolean(value))
    .sort((left, right) => right.length - left.length);

  return { repo, token, secrets, env: childEnv, runtime };
}

function commitSha(mirror: Mirror, ref: string, cwd?: string): string {
  return validated(
    git(
      mirror,
      ["rev-parse", "--verify", "--end-of-options", `${ref}^{commit}`],
      cwd,
    ),
    /^[0-9a-f]{40}$/,
    "commit SHA",
  );
}

function checkMirrorTree(
  checkout: MirrorCheckout,
  ref: string,
  expected: string,
): void {
  const actual = git(
    checkout.mirror,
    ["rev-parse", `${ref}^{tree}`],
    checkout.path,
  );
  if (actual !== expected)
    throw new Error(
      `Mirror tree ${actual} differs from source tree ${expected}`,
    );
}

async function syncCi(
  args: string[],
  env: NodeJS.ProcessEnv,
  runtime: MirrorRuntime,
): Promise<void> {
  const { values } = parseArgs({
    args,
    options: {
      ...repoOption,
      ...waitOptions,
      "source-sha": { type: "string" },
      event: { type: "string" },
      "report-dir": { type: "string" },
    },
  });
  const event = eventName(values.event ?? env.EVENT_NAME);
  if (env.GITHUB_REF !== "refs/heads/main")
    throw new Error("Mirror CI requires a run on refs/heads/main");
  const wait = pollOptions(values);
  const mirror = mirrorContext(
    { repo: values["mirror-repo"], tokenName: "MIRROR_PUSH_TOKEN" },
    env,
    runtime,
  );
  const source = commitSha(
    mirror,
    values["source-sha"] ?? env.SOURCE_SHA ?? "HEAD",
  );
  const sourceTree = git(mirror, ["rev-parse", `${source}^{tree}`]);
  const synced = withMirrorCheckout(mirror, (checkout) => {
    cloneMain(checkout);
    stageSnapshot(checkout, source);
    const changed = hasStagedChanges(checkout);
    if (changed) {
      const skip = event === "workflow_dispatch" ? " [skip ci]" : "";
      commitSnapshot(
        checkout,
        `chore(mirror): sync ${source.slice(0, 7)}${skip}\n\nSource-Commit: ${source}`,
      );
    }
    checkMirrorTree(checkout, "HEAD", sourceTree);
    const sha = commitSha(mirror, "HEAD", checkout.path);
    if (changed)
      remoteGit(checkout, [
        "push",
        "--no-follow-tags",
        "origin",
        "HEAD:refs/heads/main",
      ]);

    return { sha, event: changed ? event : "workflow_dispatch" } as const;
  });
  const dir = values["report-dir"];
  const observe = dir ? ciReporter(mirror, { dir, source, env }) : undefined;
  await verifyMirrorRun(
    mirror,
    { workflow: "ci.yml", ...synced },
    { ...wait, ref: "main", jobs: CI_JOBS, observe },
  );
}

/** Ensures the mirror tag holds the source tree and returns the commit it names. */
function syncTag(mirror: Mirror, tag: string): string {
  const ref = `refs/tags/${tag}`;
  const source = commitSha(mirror, ref);
  const sourceTree = git(mirror, ["rev-parse", `${ref}^{tree}`]);

  return withMirrorCheckout(mirror, (checkout) => {
    const existing = remoteGit(
      checkout,
      ["ls-remote", checkout.url, ref],
      checkout.temp,
    );
    cloneMain(checkout);
    if (existing) {
      remoteGit(checkout, ["fetch", "--depth=1", "--no-tags", "origin", ref]);
      checkMirrorTree(checkout, "FETCH_HEAD", sourceTree);

      return commitSha(mirror, "FETCH_HEAD", checkout.path);
    }
    git(mirror, ["checkout", "--detach", "HEAD"], checkout.path);
    stageSnapshot(checkout, ref);
    commitSnapshot(
      checkout,
      `chore(mirror): release ${tag}\n\nSource-Commit: ${source}\nSource-Tag: ${tag}`,
      true,
    );
    checkMirrorTree(checkout, "HEAD", sourceTree);
    const sha = commitSha(mirror, "HEAD", checkout.path);
    pushTag(checkout, tag);

    return sha;
  });
}

async function syncRelease(
  args: string[],
  env: NodeJS.ProcessEnv,
  runtime: MirrorRuntime,
): Promise<void> {
  const { values } = parseArgs({
    args,
    options: {
      ...repoOption,
      ...tagOption,
      ...waitOptions,
      "github-output": { type: "string" },
    },
  });
  const tag = validated(values.tag, /^v[0-9]+\.[0-9]+\.[0-9]+$/, "--tag");
  const wait = pollOptions(values);
  const mirror = mirrorContext(
    { repo: values["mirror-repo"], tokenName: "MIRROR_PUSH_TOKEN" },
    env,
    runtime,
  );
  const tagSha = syncTag(mirror, tag);
  const event = "workflow_dispatch";
  // A run can read only the Actions caches of its own ref and the default branch.
  const branch = "main";
  const { id, attempt, headSha } = await verifyMirrorRun(
    mirror,
    {
      workflow: RELEASE_WORKFLOW,
      event,
      branch,
      title: mirrorBuildTitle(tag),
    },
    {
      ...wait,
      ref: branch,
      fields: ["-f", `tag=${tag}`],
      jobs: RELEASE_TARGETS.map((target) => `build (${target})`),
    },
  );
  if (attempt !== 1)
    throw new Error(`Mirror run ${id} was re-run; start a new release build`);
  const output = values["github-output"] ?? env.GITHUB_OUTPUT;
  if (output)
    appendFileSync(
      output,
      `mirror_run_id=${id}\nmirror_run_attempt=${attempt}\nmirror_tag_sha=${tagSha}\nmirror_run_head_sha=${headSha}\nmirror_expected_event=${event}\n`,
    );
}

function expectedBuild(
  values: Partial<Record<keyof typeof buildOptions, string>>,
): ExpectedBuild {
  const object = (
    name: "expected-sha" | "expected-run-sha" | "expected-tree",
  ) => validated(values[name], GIT_SHA_RE, `--${name}`);

  validated(values["expected-attempt"], /^1$/, "--expected-attempt");

  return {
    tag: validated(values.tag, /^v[0-9]+\.[0-9]+\.[0-9]+$/, "--tag"),
    id: Number(validated(values["run-id"], /^[1-9]\d{0,14}$/, "--run-id")),
    sha: object("expected-sha"),
    ...(values["expected-run-sha"] !== undefined && {
      runSha: object("expected-run-sha"),
    }),
    tree: object("expected-tree"),
    event: eventName(values["expected-event"]),
  };
}

function downloadRelease(
  args: string[],
  env: NodeJS.ProcessEnv,
  runtime: MirrorRuntime,
): void {
  const { values } = parseArgs({
    args,
    options: {
      ...repoOption,
      ...buildOptions,
      "out-dir": { type: "string" },
      "provenance-out": { type: "string" },
    },
  });
  const expected = expectedBuild(values);
  const outDir = values["out-dir"];
  if (!outDir) throw new Error("Missing --out-dir");
  const mirror = mirrorContext(
    { repo: values["mirror-repo"], tokenName: "GH_TOKEN" },
    env,
    runtime,
  );
  const provenance = downloadBuild(mirror, expected, outDir);
  if (values["provenance-out"])
    writeFileSync(
      values["provenance-out"],
      `${JSON.stringify(provenance, null, 2)}\n`,
    );
}

export async function runMirrorCi(
  args: string[],
  env = process.env,
  runtime = systemRuntime,
): Promise<void> {
  const [command, ...flags] = args;
  switch (command) {
    case "sync-ci":
      return syncCi(flags, env, runtime);
    case "sync-release":
      return syncRelease(flags, env, runtime);
    case "download-release":
      downloadRelease(flags, env, runtime);

      return;
    case undefined:
    default:
      throw new Error("Expected sync-ci, sync-release, or download-release");
  }
}

if (import.meta.main) {
  try {
    await runMirrorCi(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
