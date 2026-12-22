import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

test("skill checker rejects metadata.version even when empty, while preserving other metadata", (t) => {
  const root = mkdtempSync(join(tmpdir(), "skills-version-test-"));

  t.after(() => rmSync(root, { recursive: true, force: true }));

  const skill = join(root, "skills", "example");
  mkdirSync(skill, { recursive: true });
  for (const version of [null, '  version: "0.1.0"\n', '  version: ""\n']) {
    writeFileSync(
      join(skill, "SKILL.md"),
      `---\nname: example\ndescription: An example skill\nmetadata:\n  author: example\n  status: draft\n${version ?? ""}---\n\nInstructions.\n`,
    );
    const result = spawnSync(
      process.execPath,
      ["scripts/check-skills.mjs", root],
      { encoding: "utf8" },
    );
    assert.equal(result.status, version === null ? 0 : 1, result.stderr);
    if (version !== null)
      assert.match(result.stderr, /releases are identified by vX\.Y\.Z tags/);
  }
});
