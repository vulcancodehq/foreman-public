import { appendFileSync, mkdirSync } from "node:fs";
import { parseArgs } from "node:util";
import { jsonRecord } from "./distribution/json.ts";
import {
  api,
  cloneMain,
  commitSnapshot,
  gh,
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
import { verifyMirrorRun, type PollOptions } from "./mirror-ci-poll.ts";
import { RELEASE_TARGETS } from "./packaging/homebrew.ts";

const DEFAULT_REPO = "vulcancodehq/foreman-public";
const repoOption = { "mirror-repo": { type: "string" } } as const;
const tagOption = { tag: { type: "string" } } as const;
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
    intervalMs: seconds(values["poll-interval-secs"], 15, "poll-interval-secs"),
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
  await verifyMirrorRun(
    mirror,
    { workflow: "ci.yml", ...synced },
    { ...wait, ref: "main", jobs: ["check"] },
  );
}

function syncTag(mirror: Mirror, tag: string) {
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

      return {
        sha: commitSha(mirror, "FETCH_HEAD", checkout.path),
        event: "workflow_dispatch",
      } as const;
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

    return { sha, event: "push" } as const;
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
  const synced = syncTag(mirror, tag);
  const id = await verifyMirrorRun(
    mirror,
    { workflow: RELEASE_WORKFLOW, ...synced },
    {
      ...wait,
      ref: `refs/tags/${tag}`,
      fields: ["-f", `tag=${tag}`],
      jobs: RELEASE_TARGETS.map((target) => `build (${target})`),
    },
  );
  const output = values["github-output"] ?? env.GITHUB_OUTPUT;
  if (output)
    appendFileSync(
      output,
      `mirror_run_id=${id}\nmirror_tag_sha=${synced.sha}\nmirror_expected_event=${synced.event}\n`,
    );
}

function tagCommit(mirror: Mirror, tag: string): Record<string, unknown> {
  const ref = jsonRecord(api(mirror, `git/ref/tags/${tag}`).object);
  if (ref.type !== "tag") return ref;
  const sha = validated(
    typeof ref.sha === "string" ? ref.sha : undefined,
    /^[0-9a-f]{40}$/,
    "annotated tag SHA",
  );

  return jsonRecord(api(mirror, `git/tags/${sha}`).object);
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
      ...tagOption,
      "run-id": { type: "string" },
      "expected-sha": { type: "string" },
      "expected-event": { type: "string" },
      "out-dir": { type: "string" },
    },
  });
  const tag = validated(values.tag, /^v[0-9]+\.[0-9]+\.[0-9]+$/, "--tag");
  const id = validated(values["run-id"], /^[0-9]+$/, "--run-id");
  const sha = validated(
    values["expected-sha"],
    /^[0-9a-f]{40}$/,
    "--expected-sha",
  );
  const event = eventName(values["expected-event"]);
  const outDir = values["out-dir"];
  if (!outDir) throw new Error("Missing --out-dir");
  const mirror = mirrorContext(
    { repo: values["mirror-repo"], tokenName: "GH_TOKEN" },
    env,
    runtime,
  );
  const commit = tagCommit(mirror, tag);
  if (commit.type !== "commit" || commit.sha !== sha)
    throw new Error(`Mirror tag ${tag} does not resolve to ${sha}`);
  const run = api(mirror, `actions/runs/${id}`);
  if (
    run.path !== `.github/workflows/${RELEASE_WORKFLOW}` ||
    run.head_sha !== sha ||
    run.event !== event ||
    run.status !== "completed" ||
    run.conclusion !== "success"
  )
    throw new Error(
      `Mirror run ${id} is not a successful ${RELEASE_WORKFLOW} ${event} run for ${sha}`,
    );
  mkdirSync(outDir, { recursive: true });
  for (const target of RELEASE_TARGETS)
    gh(
      mirror,
      "run",
      "download",
      id,
      "--repo",
      mirror.repo,
      "-n",
      `native-${target}`,
      "-D",
      outDir,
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
