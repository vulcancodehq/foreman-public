import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { realpathSync, rmSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { generateDistribution } from "../../scripts/distribution/generate.ts";
import {
  commitSecondHostMarker,
  createRepoFixture,
  fixtureToolEnv,
  hasExecutable,
  lanePtyDenied,
  normalizePathEnv,
} from "./support.ts";

const root = resolve(import.meta.dirname, "../..");

test("real host sessions activate Pair after install, replacement and rollback against loopback", (t) => {
  const normalizedPath = normalizePathEnv();
  const agyAvailable = hasExecutable("agy", normalizedPath);
  if (!agyAvailable)
    t.diagnostic("agy not found on PATH; skipping real agy session checks");
  const f = createRepoFixture(root);
  try {
    assert.notEqual(realpathSync(f.lab), realpathSync(homedir()));
    const releaseA = generateDistribution({
      source: f.source,
      destination: join(f.lab, "A"),
    });
    commitSecondHostMarker(f.source);
    const releaseB = generateDistribution({
      source: f.source,
      destination: join(f.lab, "B"),
    });
    const headless = lanePtyDenied();
    if (headless)
      t.diagnostic(
        "Seatbelt denied /dev/ptmx, so Claude and Codex session checks require a founder host",
      );
    const result = spawnSync(
      "python3",
      [
        "-B",
        "packages/pair/hosts/test/smoke-sessions.py",
        releaseA,
        releaseB,
        ...(headless ? ["--no-pty"] : []),
      ],
      {
        cwd: root,
        env: fixtureToolEnv(f.lab, normalizedPath),
        encoding: "utf8",
        timeout: 300000,
      },
    );
    assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
    assert.match(
      result.stdout,
      headless
        ? /Headless install checks passed/
        : /Fresh interactive sessions passed/,
    );
    if (agyAvailable)
      for (const stage of ["install", "replacement", "rollback"])
        assert.match(
          result.stdout,
          new RegExp(
            `${stage}: .*Antigravity \\(agy\\) turn with Pair skills passed`,
          ),
        );
  } finally {
    rmSync(f.lab, { recursive: true, force: true });
  }
});
