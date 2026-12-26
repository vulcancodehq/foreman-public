import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import type { TestContext } from "node:test";
import { runMirrorCi } from "../../scripts/mirror-ci.ts";
import type { MirrorRuntime } from "../../scripts/mirror-ci-lib.ts";
import { RELEASE_TARGETS } from "../../scripts/packaging/native-release.ts";
import { zipArchive } from "./zip.ts";

export const token = "fixture-mirror-token";
export const repo = "fixture/mirror";
export const source = "a".repeat(40);
export const tree = "b".repeat(40);
export const sha = "c".repeat(40);
/** Public main at dispatch, after the release was cloned from `sha`. */
export const runSha = "e".repeat(40);
export const tag = "v1.2.3";
export const tagRef = `refs/tags/${tag}`;
export const annotatedSha = "d".repeat(40);
const buildPath = ".github/workflows/build-binaries.yml";
export const completed = {
  id: 42,
  event: "workflow_dispatch",
  head_branch: "main",
  head_sha: runSha,
  display_title: `Build Native Binaries ${tag}`,
  status: "completed",
  conclusion: "success",
  run_attempt: 1,
  html_url: `https://github.com/${repo}/actions/runs/42`,
  path: buildPath,
};
export const completedCi = {
  ...completed,
  event: "push",
  head_sha: sha,
  display_title: "chore(mirror): sync aaaaaaa",
  path: ".github/workflows/ci.yml",
};

export const zipDigest = (zip: Buffer | undefined) =>
  `sha256:${createHash("sha256")
    .update(zip ?? "")
    .digest("hex")}`;

export const successfulJob = (name: string) => ({
  name,
  status: "completed",
  conclusion: "success",
});

export const ciJobs = ["check", "macos-e2e-summary"].map(successfulJob);

export const releaseJobs = RELEASE_TARGETS.map((target) =>
  successfulJob(`build (${target})`),
);

export const nativeFiles = RELEASE_TARGETS.map((target) => {
  const archive = `foreman-1.2.3-${target}.tar.gz`;

  return [
    { name: archive, content: `bytes of ${target}` },
    { name: `${archive}.sha256`, content: `checksum of ${target}` },
  ];
});
const nativeZips = nativeFiles.map((files) => zipArchive(files));

export const nativeArtifacts = RELEASE_TARGETS.map((target, index) => ({
  id: index + 1,
  name: `native-${target}`,
  digest: zipDigest(nativeZips[index]),
  expired: false,
  workflow_run: { id: completed.id, head_sha: runSha },
}));

type Command = Parameters<MirrorRuntime["run"]>[0];
type Run = Partial<typeof completed>;
type Target = { type: "commit" | "tag"; sha: string };
type Job = ReturnType<typeof successfulJob>;
type Failure = { stderr: string };

export interface Scenario {
  changed?: boolean;
  tagExists?: boolean;
  mirrorTree?: string;
  polls?: (Run[] | Failure)[];
  completions?: (Run | Failure)[];
  jobs?: Job[];
  jobReads?: (Job[] | Failure)[];
  dispatchFailure?: Failure;
  readMs?: number;
  run?: Run;
  ref?: Target;
  peeled?: Target;
  taggedTree?: string;
  artifacts?: object[];
  /** Replaces the ZIP served for the first artifact. */
  zip?: Buffer;
}

/** The last thing that `sync-ci` reads about a public run before it gives its verdict. */
type Read = "runs" | "run" | "jobs";

interface Refusal {
  scenario: Scenario;
  lastRead: Read;
}

function withoutSuccess({ name }: Job): [string, Refusal][] {
  const others = ciJobs.filter((job) => job.name !== name);

  const refusal = (jobs: Job[]): Refusal => ({
    scenario: { jobs },
    lastRead: "jobs",
  });

  return [
    [`missing ${name}`, refusal(others)],
    ...["skipped", "failure", "cancelled"].map(
      (conclusion): [string, Refusal] => [
        `${conclusion} ${name}`,
        refusal([...others, { ...successfulJob(name), conclusion }]),
      ],
    ),
  ];
}

const running = { ...completedCi, status: "in_progress" };

/** Public `ci.yml` runs that `sync-ci` must refuse when it polls for two seconds. */
export const refusedCiRuns: Record<string, Refusal> = {
  ...Object.fromEntries(ciJobs.flatMap(withoutSuccess)),
  "failed workflow": {
    scenario: { polls: [[{ ...completedCi, conclusion: "failure" }]] },
    lastRead: "jobs",
  },
  "startup timeout": { scenario: { polls: [[], [], []] }, lastRead: "runs" },
  "completion timeout": {
    scenario: { polls: [[running]], run: running },
    lastRead: "run",
  },
  "run of another workflow": {
    scenario: { polls: [[{ ...completedCi, path: buildPath }]] },
    lastRead: "runs",
  },
  "run without a workflow path": {
    scenario: { polls: [[{ ...completedCi, path: undefined }]] },
    lastRead: "runs",
  },
  "completed run of another workflow": {
    scenario: { polls: [[running]], run: { ...completedCi, path: buildPath } },
    lastRead: "run",
  },
  "completed run without a workflow path": {
    scenario: { polls: [[running]], run: { ...completedCi, path: undefined } },
    lastRead: "run",
  },
};

const discovered = (run: object): Scenario => ({
  jobs: releaseJobs,
  polls: [[], [{ ...completed, ...run }]],
});

/** Public builds that `sync-release` must refuse, with the last read about them. */
export const refusedReleaseBuilds: [string, Scenario, Read | undefined][] = [
  [
    "mismatched existing tag",
    { tagExists: true, mirrorTree: source },
    undefined,
  ],
  [
    "missing target job",
    { ...discovered({}), jobs: releaseJobs.slice(1) },
    "jobs",
  ],
  ["re-run build", discovered({ run_attempt: 2 }), "jobs"],
  ["run of another workflow", discovered({ path: completedCi.path }), "runs"],
  [
    "run for another tag",
    discovered({ display_title: "Build Native Binaries v1.2.4" }),
    "runs",
  ],
  ["run on another ref", discovered({ head_branch: tag }), "runs"],
  ["push run", discovered({ event: "push" }), "runs"],
  ["malformed run SHA", discovered({ head_sha: "beef" }), "runs"],
  [
    "run whose SHA changes before it completes",
    { ...discovered({ status: "queued" }), run: { head_sha: source } },
    "run",
  ],
];

function gitArgs({ args }: Command): string[] {
  let first = 0;
  while (args[first] === "-c") first += 2;

  return args.slice(first);
}

function verifyGitAuth(command: Command) {
  if (command.env?.GIT_ASKPASS) {
    const askpass = command.env.GIT_ASKPASS;
    assert.equal(command.env.MIRROR_PUSH_TOKEN, token);
    assert.equal(command.env.GIT_TERMINAL_PROMPT, "0");
    assert.equal(statSync(askpass).mode & 0o777, 0o700);
    assert.equal(statSync(dirname(askpass)).mode & 0o777, 0o700);
    assert.doesNotMatch(readFileSync(askpass, "utf8"), /fixture-mirror-token/);
  } else assert.equal(command.env?.MIRROR_PUSH_TOKEN, undefined);
}

function gitRevision(command: Command, scenario: Scenario) {
  const isTree = command.args.at(-1)?.endsWith("^{tree}");
  const id = isTree ? tree : source;
  const mirrored = isTree ? (scenario.mirrorTree ?? tree) : sha;

  return { status: 0, stdout: command.cwd ? mirrored : id };
}

function fakeGit(command: Command, scenario: Scenario) {
  const [verb, ...args] = gitArgs(command);
  verifyGitAuth(command);
  if (verb === "rev-parse") return gitRevision(command, scenario);
  if (verb === "clone") {
    const path = args.at(-1);
    assert.ok(path);
    assert.ok(args.includes(`https://github.com/${repo}.git`));
    mkdirSync(join(path, ".git"), { recursive: true });
    writeFileSync(join(path, "stale"), "previous mirror file");
  }
  if (verb === "diff")
    return { status: scenario.changed === false ? 0 : 1, stdout: "" };
  if (verb === "ls-remote")
    return { status: 0, stdout: scenario.tagExists ? `${sha}\t${tagRef}` : "" };
  assert.ok(
    [
      "clone",
      "checkout",
      "archive",
      "add",
      "commit",
      "tag",
      "push",
      "fetch",
    ].some((valid) => valid === verb),
  );

  return { status: 0, stdout: "" };
}

function response(
  value: object,
  key?: string,
): ReturnType<MirrorRuntime["run"]> {
  if ("stderr" in value && typeof value.stderr === "string")
    return { status: 1, stdout: "", stderr: value.stderr };

  return { status: 0, stdout: JSON.stringify(key ? { [key]: value } : value) };
}

const buildMetadata = (scenario: Scenario): Record<string, object> => ({
  [`git/ref/tags/${tag}`]: { object: scenario.ref ?? { type: "commit", sha } },
  [`git/tags/${annotatedSha}`]: { object: scenario.peeled },
  [`git/commits/${sha}`]: { sha, tree: { sha: scenario.taggedTree ?? tree } },
  [`actions/runs/${completed.id}/artifacts?per_page=100`]: {
    artifacts: scenario.artifacts ?? nativeArtifacts,
  },
});

function serveZip(path: string, stdoutFile: string, { zip }: Scenario) {
  const id = /\/actions\/artifacts\/([123])\/zip$/.exec(path)?.[1];
  assert.ok(id, path);
  const served = id === "1" && zip ? zip : nativeZips[Number(id) - 1];
  assert.ok(served);
  writeFileSync(stdoutFile, served, { flag: "wx" });

  return { status: 0, stdout: "" };
}

function fakeApi(scenario: Scenario) {
  const polls = scenario.polls?.[Symbol.iterator]();
  const completions = (scenario.completions ?? [])[Symbol.iterator]();
  const jobReads = (scenario.jobReads ?? [])[Symbol.iterator]();

  return (path: string) => {
    assert.ok(path.startsWith(`repos/${repo}/`));
    const endpoint = path.slice(`repos/${repo}/`.length);
    if (endpoint.startsWith("actions/workflows/")) {
      const isCi = endpoint.startsWith("actions/workflows/ci.yml/");
      const runs = polls
        ? polls.next().value
        : [isCi ? completedCi : completed];

      return response(runs ?? [], "workflow_runs");
    }
    if (/^actions\/runs\/42\/attempts\/\d+\/jobs\?per_page=100$/.test(endpoint))
      return response(jobReads.next().value ?? scenario.jobs ?? ciJobs, "jobs");
    const metadata = buildMetadata(scenario)[endpoint];
    if (metadata) return response(metadata);
    assert.equal(endpoint, `actions/runs/${completed.id}`);

    return response(
      completions.next().value ?? { ...completed, ...scenario.run },
    );
  };
}

export function fixture(t: TestContext, scenario: Scenario = {}) {
  const dir = mkdtempSync(join(tmpdir(), "foreman-mirror-test-"));
  const calls: Command[] = [];
  const api = fakeApi(scenario);
  const warnings: string[] = [];
  let time = 0;

  t.after(() => {
    rmSync(dir, { recursive: true, force: true });
    for (const { env } of calls)
      if (env?.GIT_ASKPASS)
        assert.equal(existsSync(dirname(env.GIT_ASKPASS)), false);
  });

  const runtime: MirrorRuntime = {
    run(command) {
      calls.push(command);
      assert.ok(command.args.every((arg) => !arg.includes(token)));
      if (command.file === "git") return fakeGit(command, scenario);
      if (command.file === "tar") {
        assert.ok(command.cwd);
        assert.ok(existsSync(join(command.cwd, ".git")));
        assert.equal(existsSync(join(command.cwd, "stale")), false);

        return { status: 0, stdout: "" };
      }
      assert.equal(command.env?.GH_TOKEN, token);
      assert.equal(command.env.MIRROR_PUSH_TOKEN, undefined);
      const [verb, path] = command.args;
      if (verb === "api") {
        assert.ok(path);
        if (command.stdoutFile)
          return serveZip(path, command.stdoutFile, scenario);
        time += scenario.readMs ?? 0;

        return api(path);
      }
      assert.equal(verb, "workflow");
      if (scenario.dispatchFailure) return response(scenario.dispatchFailure);

      return { status: 0, stdout: "" };
    },
    now: () => time,
    sleep: async (ms) => {
      time += ms;
    },
    log: () => {},
    warn: (line) => warnings.push(line),
  };

  const run = (args: string[], env: NodeJS.ProcessEnv = {}) =>
    runMirrorCi(
      [...args, "--mirror-repo", repo],
      {
        MIRROR_PUSH_TOKEN: token,
        GH_TOKEN: token,
        GITHUB_REF: "refs/heads/main",
        ...env,
      },
      runtime,
    );

  return { calls, dir, run, warnings, now: runtime.now };
}

export const byGit = (calls: Command[], verb: string) =>
  calls
    .filter((call) => call.file === "git")
    .map(gitArgs)
    .filter(([name]) => name === verb);

export const byGh = (calls: Command[], verb: string) =>
  calls
    .filter(({ file, args }) => file === "gh" && args[0] === verb)
    .map(({ args }) => args);

export function lastRead(calls: Command[]): Read | undefined {
  const endpoint = byGh(calls, "api").at(-1)?.[1];
  if (endpoint === undefined) return undefined;
  if (endpoint.includes("/actions/workflows/")) return "runs";

  return endpoint.includes("/jobs?") ? "jobs" : "run";
}
