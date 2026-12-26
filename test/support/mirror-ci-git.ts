import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { TestContext } from "node:test";
import { pathToFileURL } from "node:url";
import {
  systemRuntime,
  type MirrorRuntime,
} from "../../scripts/mirror-ci-lib.ts";
import { runMirrorCi } from "../../scripts/mirror-ci.ts";
import {
  ciJobs,
  completed,
  releaseJobs,
  repo,
  type successfulJob,
  tag,
  tagRef,
  token,
} from "./mirror-ci.ts";

const main = "refs/heads/main";

function localRepos(t: TestContext) {
  const dir = mkdtempSync(join(tmpdir(), "foreman-mirror-git-"));

  t.after(() => rmSync(dir, { recursive: true, force: true }));

  const source = join(dir, "source");
  const bare = join(dir, "public.git");
  const env = {
    ...process.env,
    GIT_ALLOW_PROTOCOL: "file",
    GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: `url.${pathToFileURL(bare).href}.insteadOf`,
    GIT_CONFIG_VALUE_0: `https://github.com/${repo}.git`,
    GITHUB_OUTPUT: join(dir, "github-output"),
    GITHUB_REF: main,
    MIRROR_PUSH_TOKEN: token,
    SOURCE_SHA: undefined,
  };

  const git = (cwd: string, ...args: string[]) =>
    execFileSync("git", args, {
      cwd,
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();

  const commit = (contents: string) => {
    writeFileSync(join(source, "contents"), contents);
    git(source, "add", "-A");
    git(source, "commit", "-m", contents);
  };

  git(dir, "init", "--initial-branch=main", source);
  git(dir, "init", "--bare", "--initial-branch=main", bare);
  commit("seed");
  git(source, "push", bare, main);

  return { source, bare, env, git, commit };
}

function verifyAskpass(askpass: string, env: NodeJS.ProcessEnv) {
  const prompts = [
    ["Username for 'https://github.com':", 0, "x-access-token"],
    ["Password for 'https://github.com':", 0, token],
    ["unexpected prompt", 1, ""],
  ] as const;
  for (const [prompt, status, output] of prompts) {
    const result = spawnSync("/bin/sh", [askpass, prompt], {
      env,
      encoding: "utf8",
    });
    assert.ifError(result.error);
    assert.equal(result.status, status);
    assert.equal(result.stdout.trim(), output);
  }
}

function fakeGitHub(
  { bare, git }: ReturnType<typeof localRepos>,
  jobs: ReturnType<typeof successfulJob>[],
) {
  let dispatches = 0;

  const run: MirrorRuntime["run"] = ({ args }) => {
    const [command, path] = args;
    if (command === "workflow") {
      assert.equal(path, "run");
      dispatches++;

      return { status: 0, stdout: "" };
    }
    assert.equal(command, "api");
    assert.ok(path);
    if (
      path ===
      `repos/${repo}/actions/runs/${completed.id}/attempts/1/jobs?per_page=100`
    )
      return { status: 0, stdout: JSON.stringify({ jobs }) };
    const workflow = /\/actions\/workflows\/([\w.-]+)\/runs\?/.exec(path)?.[1];
    assert.ok(workflow, path);
    const query = new URL(path, "https://api.github.com/").searchParams;
    const event = query.get("event");
    const head_sha = query.get("head_sha") ?? git(bare, "rev-parse", main);
    const workflow_runs =
      event === "workflow_dispatch" && dispatches === 0
        ? []
        : [
            {
              ...completed,
              event,
              head_sha,
              path: `.github/workflows/${workflow}`,
            },
          ];

    return { status: 0, stdout: JSON.stringify({ workflow_runs }) };
  };

  return { run, dispatches: () => dispatches };
}

async function syncLocalMirror(
  fixture: ReturnType<typeof localRepos>,
  args: string[],
  jobs: ReturnType<typeof successfulJob>[],
) {
  const gh = fakeGitHub(fixture, jobs);
  let askpass: string | undefined;
  await runMirrorCi([...args, "--mirror-repo", repo], fixture.env, {
    ...systemRuntime,
    run(command) {
      if (command.file === "gh") return gh.run(command);
      if (!askpass && command.env?.GIT_ASKPASS) {
        askpass = command.env.GIT_ASKPASS;
        verifyAskpass(askpass, command.env);
      }
      const cwd = command.cwd ?? fixture.source;
      if (args[0] === "sync-release" && command.args.includes("commit")) {
        const head = systemRuntime.run({
          ...command,
          cwd,
          args: ["symbolic-ref", "--quiet", "HEAD"],
        });
        assert.equal(head.status, 1);
      }

      return systemRuntime.run({ ...command, cwd });
    },
    sleep: async () => {
      throw new Error("Synthetic GitHub run must complete immediately");
    },
    log: () => {},
  });
  assert.ok(askpass);
  assert.equal(existsSync(askpass), false);

  return gh.dispatches();
}

export async function verifyLocalMirror(t: TestContext) {
  const fixture = localRepos(t);
  const { bare, source, env, git, commit } = fixture;
  const syncCi = ["sync-ci", "--event=push"];
  commit("checked tree");
  assert.equal(await syncLocalMirror(fixture, syncCi, ciJobs), 0);
  const publicMain = git(bare, "rev-parse", main);
  assert.notEqual(publicMain, git(source, "rev-parse", main));
  assert.equal(
    git(bare, "rev-parse", `${main}^{tree}`),
    git(source, "rev-parse", `${main}^{tree}`),
  );
  assert.equal(await syncLocalMirror(fixture, syncCi, ciJobs), 1);
  assert.equal(git(bare, "rev-parse", main), publicMain);
  commit("release tree");
  git(source, "tag", tag);
  assert.equal(
    await syncLocalMirror(fixture, ["sync-release", "--tag", tag], releaseJobs),
    1,
  );
  const tagSha = git(bare, "rev-parse", tagRef);
  assert.notEqual(tagSha, publicMain);
  const output = readFileSync(env.GITHUB_OUTPUT, "utf8").split("\n");
  assert.ok(output.includes(`mirror_tag_sha=${tagSha}`));
  assert.ok(output.includes(`mirror_run_head_sha=${publicMain}`));
  assert.equal(
    git(bare, "rev-parse", `${tagRef}^{tree}`),
    git(source, "rev-parse", `${tagRef}^{tree}`),
  );
  assert.equal(git(bare, "rev-parse", `${tagRef}^`), publicMain);
  assert.equal(git(bare, "rev-parse", main), publicMain);
}
