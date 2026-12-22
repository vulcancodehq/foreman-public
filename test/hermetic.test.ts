import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { tmpdir, userInfo } from "node:os";
import { isAbsolute, relative } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

test("test processes use a temporary home and synthetic Git configuration", () => {
  assert.ok(process.env.HOME);
  const path = relative(realpathSync(tmpdir()), realpathSync(process.env.HOME));
  assert.ok(path && !path.startsWith("..") && !isAbsolute(path));
  assert.notEqual(process.env.HOME, userInfo().homedir);
  assert.ok(process.env.GIT_CONFIG_GLOBAL?.startsWith(process.env.HOME));
  const git = spawnSync(
    "git",
    ["config", "--global", "--get", "commit.gpgsign"],
    { encoding: "utf8" },
  );
  assert.equal(git.status, 0, git.stderr);
  assert.equal(git.stdout.trim(), "false");
});

for (const shell of ["/bin/sh", "/bin/bash", "/bin/zsh"]) {
  test(
    `${shell} login startup preserves the test PATH`,
    { skip: !existsSync(shell) },
    () => {
      const result = spawnSync(shell, ["-lc", 'printf "%s" "$PATH"'], {
        encoding: "utf8",
      });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout, process.env.PATH);
    },
  );
}

test("each self-contained test suite imports its environment preload", () => {
  for (const [file, script, preload] of [
    ["package.json", "test:repo", "./test/support/hermetic.ts"],
    ["packages/workflow/package.json", "test", "./tests/hermetic.mjs"],
  ]) {
    const pkg = JSON.parse(readFileSync(file!, "utf8"));
    assert.ok(pkg.scripts[script!].includes(`--import ${preload}`), file!);
  }
});

test("the test bootstrap preserves SSH origins despite inherited Git command configuration", () => {
  const bootstrap = fileURLToPath(
    new URL("./support/hermetic.ts", import.meta.url),
  );
  const script = `
    const { execFileSync } = require("node:child_process");
    const git = (...args) => execFileSync("git", args, {
      cwd: process.env.HOME,
      encoding: "utf8",
    }).trim();
    git("init");
    git("remote", "add", "origin", "git@github.com:owner/repo.git");
    process.stdout.write(git("remote", "get-url", "origin"));
  `;
  for (const config of [
    {
      GIT_CONFIG_COUNT: "1",
      GIT_CONFIG_KEY_0: "url.https://github.com/.insteadOf",
      GIT_CONFIG_VALUE_0: "git@github.com:",
    },
    {
      GIT_CONFIG_PARAMETERS:
        "'url.https://github.com/.insteadOf=git@github.com:'",
    },
  ]) {
    const child = spawnSync(
      process.execPath,
      ["--import", bootstrap, "-e", script],
      {
        env: { ...process.env, ...config },
        encoding: "utf8",
      },
    );
    assert.equal(child.status, 0, child.stderr);
    assert.equal(child.stdout, "git@github.com:owner/repo.git");
  }
});
