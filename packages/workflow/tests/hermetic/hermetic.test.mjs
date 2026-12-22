import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

test("the test bootstrap preserves SSH origins despite inherited Git command configuration", () => {
  const bootstrap = fileURLToPath(new URL("../hermetic.mjs", import.meta.url));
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
