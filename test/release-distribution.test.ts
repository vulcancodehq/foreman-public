import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
} from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { isolateDistributionGitDiscovery } from "./support/distribution-env.ts";
import { readDistributionReceipt } from "./support/distribution-receipt.ts";
import { releasePublishFake } from "./support/release-publish-fake.ts";
import { releaseFixture } from "./support/release-fixture.ts";

const gitCeiling = isolateDistributionGitDiscovery();

test("signed coordinated releases recover drafts, skip stale runs, verify, plan and roll back", async () => {
  const f = await releaseFixture();
  try {
    const home = join(f.lab, "home");
    mkdirSync(home);
    const env = {
      PATH: process.env.PATH,
      HOME: home,
      TMPDIR: f.lab,
      GIT_CEILING_DIRECTORIES: gitCeiling,
    };
    const { run: isolated } =
      await import("../scripts/distribution/generate.ts");
    for (const [release, tag, checked] of [
      [f.first, f.firstTag, f.firstChecked],
      [f.second, f.secondTag, f.secondChecked],
    ] as const) {
      f.git("verify-tag", tag);
      f.git("verify-commit", `${tag}^{commit}`);
      assert.equal(f.git("rev-parse", `${tag}^`), checked);
      const receipt = readDistributionReceipt(release);
      assert.equal(
        receipt.source.commit,
        f.git("rev-parse", `${tag}^{commit}`),
      );
      assert.equal(receipt.components.foreman.version, tag.slice(1));
      assert.equal(receipt.components.foreman.distribution, "native");
      assert.equal(receipt.components.foreman.package, undefined);
      assert.ok(receipt.files["CHANGELOG.md"]);
      const archive = `foreman-distribution-${tag.slice(1)}.tar.gz`;
      assert.deepEqual(
        readdirSync(join(f.lab, tag)).sort(),
        [archive, `${archive}.sha256`, "release.json"].sort(),
      );
      const digest = createHash("sha256")
        .update(readFileSync(join(f.lab, tag, archive)))
        .digest("hex");
      assert.equal(
        readFileSync(join(f.lab, tag, `${archive}.sha256`), "utf8"),
        `${digest}  ${archive}\n`,
      );
      assert.deepEqual(
        readFileSync(join(release, "release.json")),
        readFileSync(join(f.lab, tag, "release.json")),
      );
      isolated(
        f.lab,
        process.execPath,
        [join(release, "install.mjs"), "verify"],
        env,
      );
      for (const host of ["claude", "codex", "agy"]) {
        const pluginDir = join(release, host, "plugins/pair");
        assert.equal(existsSync(join(pluginDir, "bin")), false);
        assert.ok(
          existsSync(join(pluginDir, "skills/implement/SKILL.md")),
          `${host}: missing implement skill`,
        );
        const configEntry =
          host === "claude"
            ? join(pluginDir, "commands/config.md")
            : join(pluginDir, "skills/config/SKILL.md");
        assert.match(readFileSync(configEntry, "utf8"), /pair config show/);
      }
    }

    const planFor = (host: string, release: string, previous: string) =>
      jsonRecord(
        JSON.parse(
          isolated(
            f.lab,
            process.execPath,
            [
              join(release, "install.mjs"),
              "plan",
              host,
              "--previous",
              previous,
              "--json",
            ],
            env,
          ),
        ),
      );

    for (const host of ["claude", "codex", "agy"])
      assert.deepEqual(
        planFor(host, f.second, f.first).rollback,
        planFor(host, f.first, f.second).install,
      );
    for (const release of [f.first, f.second, f.first]) {
      isolated(
        f.lab,
        process.execPath,
        [join(release, "install.mjs"), "link-skills"],
        env,
      );
      assert.equal(
        realpathSync(join(home, ".agents/skills/plan-release")),
        join(release, "skills/plan-release"),
      );
    }
  } finally {
    f.cleanup();
  }
});

test("refreshed reconciliation when release history exceeds 1 MiB", async (t) => {
  const fixture = releasePublishFake();

  t.after(fixture.cleanup);

  const recovered = fixture.scenario();
  recovered.publish();
  assert.deepEqual(
    recovered.reads,
    [1, 2, 3],
    "reconciliation must restart at page 1 and read past a full matching page",
  );
  assert.equal(recovered.release.draft, true);
  for (const [fault, message] of [
    ["missing", /Draft asset inventory differs/],
    ["duplicate asset", /Draft asset inventory differs/],
    ["published", /Published release is immutable/],
    ["absent", /Expected exactly one release draft/],
  ] as const) {
    const scenario = fixture.scenario(fault);
    assert.throws(() => scenario.publish(), message);
    assert.equal(scenario.release.draft, true);
  }
});
