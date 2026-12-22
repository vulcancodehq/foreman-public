import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const script = new URL("../scripts/check-pr-title.ts", import.meta.url)
  .pathname;

const run = (title: string) =>
  spawnSync(process.execPath, [script], {
    encoding: "utf8",
    env: { ...process.env, PR_TITLE: title },
  });

test("accepts release-aware Conventional Commit titles", () => {
  for (const title of [
    "feat(run): add a feature",
    "feat(run)!: break an API",
    "fix: repair release CI",
  ]) {
    const result = run(title);
    assert.equal(result.status, 0, `${title}: ${result.stderr}`);
  }
});

test("rejects nonconventional titles", () => {
  for (const title of [
    "run: add a feature",
    "feat(run):",
    "feat(run): ",
    "Feat(run): add a feature",
  ]) {
    const result = run(title);
    assert.equal(result.status, 1, title);
    assert.match(
      result.stderr,
      /PR title must be a Conventional Commit header/,
    );
  }
});
