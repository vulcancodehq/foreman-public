import assert from "node:assert/strict";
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

export const token = "fixture-mirror-token";
export const repo = "fixture/mirror";
export const source = "a".repeat(40);
const tree = "b".repeat(40);
export const sha = "c".repeat(40);
export const tag = "v1.2.3";
export const tagRef = `refs/tags/${tag}`;
export const annotatedSha = "d".repeat(40);
const buildPath = ".github/workflows/build-binaries.yml";
export const completed = {
  id: 42,
  event: "push",
  head_sha: sha,
  status: "completed",
  conclusion: "success",
  html_url: `https://github.com/${repo}/actions/runs/42`,
  path: buildPath,
};

export const successfulJob = (name: string) => ({
  name,
  status: "completed",
  conclusion: "success",
});

export const releaseJobs = RELEASE_TARGETS.map((target) =>
  successfulJob(`build (${target})`),
);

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
}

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

function fakeApi(scenario: Scenario) {
  const polls = (scenario.polls ?? [[completed]])[Symbol.iterator]();
  const completions = (scenario.completions ?? [])[Symbol.iterator]();
  const jobReads = (scenario.jobReads ?? [])[Symbol.iterator]();

  return (path: string) => {
    assert.ok(path.startsWith(`repos/${repo}/`));
    const endpoint = path.slice(`repos/${repo}/`.length);
    if (endpoint.startsWith("actions/workflows/"))
      return response(polls.next().value ?? [], "workflow_runs");
    if (endpoint === `actions/runs/${completed.id}/jobs?per_page=100`)
      return response(
        jobReads.next().value ?? scenario.jobs ?? [successfulJob("check")],
        "jobs",
      );
    if (endpoint === `git/ref/tags/${tag}`)
      return response({ object: scenario.ref ?? { type: "commit", sha } });
    if (endpoint === `git/tags/${annotatedSha}`)
      return response({ object: scenario.peeled });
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
        time += scenario.readMs ?? 0;

        return api(path);
      }
      assert.ok(verb === "workflow" || verb === "run");
      if (verb === "workflow" && scenario.dispatchFailure)
        return response(scenario.dispatchFailure);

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
