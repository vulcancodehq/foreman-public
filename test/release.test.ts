import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  cpSync,
  existsSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { runInNewContext } from "node:vm";
import { isMap, isSeq, parseDocument } from "yaml";
import { jsonRecord, readJsonRecord } from "../scripts/distribution/json.ts";
import {
  ROOT_HELPERS,
  deriveBinaryInventory,
  parseBinaryInventory,
  readBinaryInventory,
  releaseBuildArgs,
  smokeCheckBinaries,
} from "../scripts/packaging/binary-inventory.ts";
import {
  extractWorkspaceMembers,
  syncCargoWorkspaceVersion,
} from "../scripts/packaging/cargo-version.ts";
import {
  bumpType,
  changedSource,
  nextVersion,
  planRelease,
  publish,
  releaseMain,
  run,
  sourcePath,
  syncCargoWorkspaceVersion as syncFromRelease,
  verifyVersionTag,
  type Command,
} from "../scripts/release.ts";
import { mirrorBuildTitle } from "../scripts/mirror-ci-poll.ts";
import {
  buildProvenance,
  type PublicationResult,
  type PublicationSource,
} from "../scripts/packaging/publish-release.ts";
import { stageNativeBundle } from "../scripts/packaging/native-release.ts";
import {
  NATIVE_BINARIES,
  SHIPPED_CARGO_PACKAGES,
} from "../scripts/packaging/released-programs.ts";
import { resolveBaseline } from "../scripts/packaging/release-baseline.ts";
import {
  parseBuildProvenance,
  parseCandidatePublication,
  parseDraftIntent,
  publisherFromEnv,
  type DraftIntentRecord,
} from "../scripts/packaging/release-records.ts";
import { verifySignedTag } from "../scripts/packaging/release-tag.ts";
import {
  draftIntentWriter,
  releaseStateStore,
} from "../scripts/packaging/release-state.ts";
import { bundleOptions, program, workspace } from "./support/native-bundle.ts";
import {
  hostRelease,
  releaseHost,
  type HostAsset,
  type HostFaults,
} from "./support/release-host.ts";
import {
  addBaseline,
  alternateRelease,
  assetNames,
  assetRecords,
  at,
  baselineTag,
  candidatePath,
  candidatePublisher,
  changeRecordedHash,
  changedBaselines,
  draftFaults,
  draftPath,
  driftedBuilds,
  driftedReleases,
  incompleteUploads,
  mirrorProvenance,
  movedBaselines,
  noBaseline,
  pendingDraft,
  publicationLab,
  publisherRun,
  reauthorize,
  releaseTag,
  replacedDistributions,
  requestIds,
  taggedIdentity,
  untrustedDrafts,
  withDraft,
  type Lab,
  type Publication,
} from "./support/release-publication.ts";
import { exec, fixture, type Fixture } from "./support/release-repo.ts";

test("source path policy and version bumps", () => {
  for (const path of [
    "scripts/distribution/generate.ts",
    "scripts/distribution/install.mjs",
    "packages/pair/skills/review/SKILL.md",
    "packages/pair/hosts/claude/commands/review.md",
    "packages/pair/hosts/codex/skills/review/SKILL.md",
    "packages/pair/hosts/agy/plugin.json",
    "packages/pair/hosts/agy/skills/review/SKILL.md",
    "packages/pair/config.schema.json",
    "packages/pair/launcher.schema.json",
    "packages/pair/qa-scenario.schema.json",
    "packages/pair/qa-replay-manifest.schema.json",
    "packages/pair/qa-assessment.schema.json",
    "packages/pair/qa-publication.schema.json",
    "packages/pair/qa-attestation.schema.json",
    "packages/pair/qa-gate.schema.json",
    "packages/pair/qa-status.schema.json",
    "packages/pair/LICENSE",
    "packages/workflow/skills/plan-release/SKILL.md",
    "packages/pair/package.json",
    "packages/workflow/package.json",
    "contract/package.json",
    "contract/CONTRACT.md",
    "contract/schema/a.json",
    "contract/examples/snapshot.json",
    "skills/a/SKILL.md",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "crates/foreman-cli/src/main.rs",
    "crates/foreman-diagd/src/config.rs",
    "scripts/qa/capture-shim.mjs",
    "scripts/launchd/com.vulcancodehq.foreman.diagd.plist",
    "packaging/homebrew/foreman.rb.tmpl",
    "packaging/notices/reviewed.json",
    "scripts/packaging/native-release.ts",
    "package.json",
  ])
    assert.ok(sourcePath(path), path);
  for (const path of [
    "src/a.ts",
    "scripts/build.ts",
    "tsconfig.json",
    "tsconfig.build.json",
    "pnpm-lock.yaml",
    "crates/foreman-bench/src/main.rs",
    "crates/foreman-e2e/src/bin/foreman-e2e-pair.rs",
    "crates/foreman-test-support/src/lib.rs",
    "packages/pair/bin/pair.mjs",
    "packages/pair/test/a.test.mjs",
    "packages/pair/hosts/test/host_sessions.py",
    "packages/workflow/tests/a.test.mjs",
    "packages/workflow/scripts/check-skills.mjs",
    "test/a.test.ts",
    "docs/releases.md",
    "README.md",
    "AGENTS.md",
    "changes/100-package.md",
    "CHANGELOG.md",
    ".github/workflows/ci.yml",
    "pilot/a",
    "contract/fixtures/a",
    "scripts/release.ts",
    "scripts/check-pr-title.ts",
  ])
    assert.ok(!sourcePath(path), path);
  assert.equal(bumpType("feat!: break API"), "major");
  assert.equal(bumpType("fix(cli)!: break API"), "major");
  assert.equal(
    bumpType("fix: repair\n\nBREAKING CHANGE: changed output"),
    "major",
  );
  assert.equal(bumpType("feat(cli): add output\n\n* fix: nested"), "minor");
  assert.equal(bumpType("package: release\n\n* feat: nested"), "patch");
  assert.equal(nextVersion("0.1.0", "major"), "0.2.0");
  assert.equal(nextVersion("1.2.3", "major"), "2.0.0");
});

test("first release uses 0.1.0, fragments, a signed commit and tag, and atomic push", async () => {
  const f = fixture();
  try {
    const expected = f.git("rev-parse", "HEAD");
    const plan = planRelease(f.source, "HEAD", "2026-09-28");
    assert.ok(plan);
    assert.equal(plan.version, "0.1.0");
    assert.equal(plan.type, "initial");
    assert.match(plan.notes, /### feat\(package\): package foreman/);
    const output = join(f.directory, "output");
    await releaseMain(f.source, expected, (tag) => tag, run, output);
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
    assert.equal(f.git("rev-parse", "HEAD^"), expected);
    assert.equal(f.git("rev-parse", "origin/main"), f.git("rev-parse", "HEAD"));
    assert.equal(
      f.git("rev-parse", "v0.1.0^{commit}"),
      f.git("rev-parse", "HEAD"),
    );
    assert.equal(verifyVersionTag(f.source, "v0.1.0"), expected);
    assert.match(
      readFileSync(join(f.source, "CHANGELOG.md"), "utf8"),
      /## 0\.1\.0 —/,
    );
  } finally {
    f.cleanup();
  }
});

test("only release content counts, package development fields are ignored, and a revert releases nothing", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const old = f.git("rev-parse", "HEAD");
    f.change("docs/note.md", "docs\n", "docs: note");
    f.change("test/new.test.ts", "test\n", "test: add test");
    f.change("changes/101-note.md", "# docs: note\n", "docs: fragment");
    f.change("pnpm-lock.yaml", "lock\n", "chore: lock");
    const pkg = readJsonRecord(join(f.source, "package.json"));
    pkg.devDependencies = { typescript: "^7" };
    pkg.packageManager = "pnpm@11";
    jsonRecord(pkg.scripts).test = "node --test";
    f.change("package.json", JSON.stringify(pkg) + "\n", "chore: dev metadata");
    for (const path of [
      "packages/pair/package.json",
      "packages/workflow/package.json",
      "contract/package.json",
    ]) {
      f.change(
        path,
        JSON.stringify({
          version: "1.0.0",
          engines: { node: ">=24" },
          interfaces: { api: 1 },
        }),
        "feat: component",
      );
      const base = f.git("rev-parse", "HEAD");
      f.change(
        path,
        JSON.stringify({
          description: "development metadata",
          version: "1.0.0",
          engines: { node: ">=24" },
          interfaces: { api: 1 },
        }),
        "chore: description",
      );
      assert.deepEqual(changedSource(f.source, base, "HEAD"), []);
      for (const field of ["version", "engines", "interfaces"]) {
        const pkg = readJsonRecord(join(f.source, path));
        pkg[field] = field === "version" ? "1.0.1" : { changed: true };
        const prior = f.git("rev-parse", "HEAD");
        f.change(path, JSON.stringify(pkg), "fix: compatibility");
        assert.deepEqual(changedSource(f.source, prior, "HEAD"), [path]);
      }
      f.git("reset", "--hard", base + "^");
    }
    assert.deepEqual(changedSource(f.source, old, "HEAD"), []);
    assert.equal(planRelease(f.source), null);
    f.change("crates/foreman-cli/src/main.rs", "changed\n", "fix: change");
    assert.equal(planRelease(f.source)?.version, "0.1.1");
    f.change("crates/foreman-cli/src/main.rs", "first\n", "fix: revert");
    assert.equal(planRelease(f.source), null);
  } finally {
    f.cleanup();
  }
});

test("a runtime lifecycle script change alone triggers a release", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const released = f.git("rev-parse", "HEAD");
    for (const script of ["postinstall", "preinstall", "install"]) {
      f.git("reset", "--hard", released);
      const pkg = readJsonRecord(join(f.source, "package.json"));
      const scripts = jsonRecord(pkg.scripts);
      scripts[script] = "node scripts/install.js";
      f.change(
        "package.json",
        JSON.stringify(pkg) + "\n",
        `fix: add ${script}`,
      );
      assert.deepEqual(changedSource(f.source, released, "HEAD"), [
        "package.json",
      ]);
      assert.equal(planRelease(f.source)?.version, "0.1.1");
      delete scripts[script];
      f.change(
        "package.json",
        JSON.stringify(pkg) + "\n",
        `fix: remove ${script}`,
      );
      assert.equal(planRelease(f.source), null);
    }
  } finally {
    f.cleanup();
  }
});

test("strongest source commit decides bump and subject beats body", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    f.change(
      "crates/foreman-cli/src/main.rs",
      "second\n",
      "package: update\n\n* feat(cli): only in body",
    );
    assert.equal(planRelease(f.source)?.version, "0.1.1");
    f.change(
      "crates/foreman-cli/src/main.rs",
      "third\n",
      "feat(cli): actual subject\n\n* fix: nested",
    );
    assert.equal(planRelease(f.source)?.version, "0.2.0");
    f.change(
      "crates/foreman-cli/src/main.rs",
      "fourth\n",
      "fix(cli)!: break API",
    );
    assert.equal(planRelease(f.source)?.version, "0.2.0");
  } finally {
    f.cleanup();
  }
});

test("hand-edited version is rejected and a missing signing key prevents push", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    f.change(
      "package.json",
      '{"name":"@vulcancodehq/foreman","version":"0.9.0"}\n',
      "chore: bad version",
    );
    assert.throws(
      () => planRelease(f.source),
      /does not match highest release tag/,
    );
    f.git("reset", "--hard", "v0.1.0");
    f.change("crates/foreman-cli/src/main.rs", "next\n", "fix: next");
    f.git("push", "origin", "main");
    f.git("config", "user.signingkey", join(f.directory, "missing-key"));
    const expected = f.git("rev-parse", "HEAD");
    await assert.rejects(
      releaseMain(f.source, expected, () => null),
      /failed/,
    );
    assert.equal(f.git("rev-parse", "origin/main"), expected);
  } finally {
    f.cleanup();
  }
});

test("a retry recovers the same tag; a stale run skips newer main", async () => {
  const f = fixture();
  try {
    const original = f.git("rev-parse", "HEAD");
    let calls = 0;
    await assert.rejects(
      releaseMain(f.source, original, () => {
        calls++;
        throw new Error("publish interrupted");
      }),
      /publish interrupted/,
    );
    assert.equal(calls, 1);
    f.git("reset", "--hard", original);
    const output = join(f.directory, "output");
    await releaseMain(
      f.source,
      original,
      (tag) => {
        calls++;

        return tag;
      },
      run,
      output,
    );
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
    assert.equal(calls, 2);
    f.git("reset", "--hard", "v0.1.0");
    f.change("crates/foreman-cli/src/main.rs", "new source\n", "fix: new");
    f.git("push", "origin", "main");
    f.git("reset", "--hard", original);
    assert.equal(
      await releaseMain(
        f.source,
        original,
        () => {
          calls++;
          throw new Error("must not publish or upload assets");
        },
        run,
        output,
      ),
      "Skipped stale CI commit",
    );
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
    assert.equal(calls, 2, "stale run must not reach asset publication");
  } finally {
    f.cleanup();
  }
});

test("a new push prepares both drafts but only requests binaries for the new tag", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const next = f.change(
      "crates/foreman-cli/src/main.rs",
      "new source\n",
      "fix: new",
    );
    f.git("push", "origin", "main");
    const calls: string[] = [];
    const output = join(f.directory, "output");
    await releaseMain(
      f.source,
      next,
      (tag) => {
        calls.push(tag);

        return tag;
      },
      run,
      output,
    );
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.1\n");
    assert.deepEqual(calls, ["v0.1.0", "v0.1.1"]);
  } finally {
    f.cleanup();
  }
});

test("escaped fallback notes when no fragment was added", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    f.change(
      "crates/foreman-cli/src/main.rs",
      "next\n",
      "fix(cli): escape `code` and @person",
    );
    const plan = planRelease(f.source);
    assert.ok(plan);
    assert.match(plan.notes, /\\`code\\`/);
    assert.match(plan.notes, /&#64;person/);
  } finally {
    f.cleanup();
  }
});

const fragmentNoteCases: [string, [string, string][], string | RegExp][] = [
  [
    "feat(release): mixed fragments",
    [
      ["changes/README.md", "# Change fragments\n"],
      ["changes/nested/ignored.md", "# chore: nested\n"],
      ["changes/sl-1b-shift-left.md", "# feat(refine): second unnumbered\n"],
      ["changes/100-second-issue.md", "# fix(cli): hundredth issue\n"],
      [
        "changes/multi-host-isolation.md",
        "# feat(isolation): first unnumbered\n",
      ],
      ["changes/20-first-issue.md", "# fix(cli): twentieth issue\n"],
    ],
    [
      "## 0.2.0 — 2026-12-29",
      "",
      "### fix(cli): twentieth issue",
      "",
      "### fix(cli): hundredth issue",
      "",
      "### feat(isolation): first unnumbered",
      "",
      "### feat(refine): second unnumbered",
      "",
    ].join("\n"),
  ],
  [
    "fix(release): unnumbered only",
    [
      ["changes/sl-0b-second.md", "# fix: sl-0b\n"],
      ["changes/sl-0a-first.md", "# fix: sl-0a\n"],
    ],
    "## 0.1.1 — 2026-12-29\n\n### fix: sl-0a\n\n### fix: sl-0b\n",
  ],
  [
    "fix(release): lowercase readme is not README.md",
    [["changes/readme.md", "# fix(docs): lowercase readme note\n"]],
    "## 0.1.1 — 2026-12-29\n\n### fix(docs): lowercase readme note\n",
  ],
  [
    "fix(release): fallback when only readme added",
    [["changes/README.md", "# Change fragments\n"]],
    /fallback when only readme added/,
  ],
];

test("release notes include numbered and unnumbered changes/*.md fragments in deterministic order and exclude README", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const released = f.git("rev-parse", "HEAD");
    for (const [subject, files, expected] of fragmentNoteCases) {
      f.git("reset", "--hard", released);
      f.change("crates/foreman-cli/src/main.rs", `${subject}\n`, subject);
      for (const [path, content] of files)
        f.change(path, content, `add ${path}`);
      const plan = planRelease(f.source, "HEAD", "2026-12-29");
      assert.ok(plan);
      if (typeof expected === "string") assert.equal(plan.notes, expected);
      else {
        assert.doesNotMatch(plan.notes, /Change fragments/);
        assert.match(plan.notes, expected);
      }
    }
  } finally {
    f.cleanup();
  }
});

function draftPublisher(f: Fixture, faults: HostFaults = {}) {
  const host = releaseHost(faults);
  const clock = { hour: 1 };
  const recordDraft = draftIntentWriter(
    releaseStateStore(host.command),
    publisherRun,
    () => at(clock.hour),
  );

  const prepare = (tag: string) =>
    publish(tag, { cwd: f.source, cmd: host.command, recordDraft });

  return { host, clock, prepare, intent: () => host.state.files()[draftPath] };
}

const draftAttempt = [
  "state v0.1.0: draft_pending",
  "upload v0.1.0 --clobber",
  "state v0.1.0: draft_ready",
];

test("publisher records draft intent before creating a draft and again once it is verified", async (t) => {
  const f = fixture();

  t.after(() => f.cleanup());

  await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
  const faults: HostFaults = {};
  const { host, clock, prepare, intent } = draftPublisher(f, faults);
  assert.equal(prepare(releaseTag), releaseTag);
  assert.deepEqual(
    host.log,
    draftAttempt.toSpliced(1, 0, "create v0.1.0 --draft"),
  );
  const { id, draft, assets } = host.catalog.find(releaseTag);
  assert.equal(draft, true);
  assert.deepEqual(
    assets.map(({ name }) => name),
    assetNames.distribution,
  );
  const ready = {
    schema_version: 1,
    kind: "draft_intent",
    repository: "vulcancodehq/foreman",
    tag: releaseTag,
    version: "0.1.0",
    ...taggedIdentity(f),
    status: "draft_ready",
    created_at: at(1).toISOString(),
    updated_at: at(1).toISOString(),
    publisher: publisherRun,
    release_id: id,
    distribution_assets: assetRecords(host, releaseTag),
  };
  assert.deepEqual(intent(), ready);

  clock.hour = 5;
  for (const fault of [{ state: "starter" }, { size: 2 }]) {
    faults.uploaded = (release) =>
      Object.assign(release.assets[0] ?? {}, fault);
    assert.throws(() => prepare(releaseTag), /v0\.1\.0/);
    assert.deepEqual(intent(), {
      ...ready,
      status: "draft_pending",
      updated_at: at(5).toISOString(),
      distribution_assets: [],
    });
  }
});

test("publisher recovers partial uploads and skips published releases", async (t) => {
  const f = fixture();

  t.after(() => f.cleanup());

  await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
  const { host, prepare, intent } = draftPublisher(f);
  prepare(releaseTag);
  const release = host.catalog.find(releaseTag);
  for (const fault of [{ size: 2 }, ...incompleteUploads]) {
    Object.assign(release.assets[0] ?? {}, fault);
    host.log.length = 0;
    prepare(releaseTag);
    assert.deepEqual(host.log, draftAttempt);
    assert.equal(release.assets.length, 3);
  }

  const [native = ""] = assetNames.native;
  host.catalog.attach(releaseTag, native, Buffer.from("native"));
  const output = join(f.directory, "output");
  const head = f.git("rev-parse", "HEAD");
  await releaseMain(f.source, head, prepare, run, output);
  assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
  assert.equal(release.draft, true);
  assert.equal(release.assets.length, 4);
  assert.partialDeepStrictEqual(intent(), {
    status: "draft_ready",
    distribution_assets: assetRecords(host, releaseTag).filter(
      ({ name }) => name !== native,
    ),
  });

  release.draft = false;
  host.log.length = 0;
  await releaseMain(f.source, head, prepare, run, output);
  assert.deepEqual(host.log, []);
  assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
});

test("a competing push rejects both release refs", async () => {
  const f = fixture();
  try {
    const expected = f.git("rev-parse", "HEAD");
    const competitor = join(f.directory, "competitor");
    let raced = false;

    const command: Command = (file, args, cwd = f.source) => {
      if (
        !raced &&
        file === "git" &&
        args[0] === "push" &&
        args[1] === "--atomic"
      ) {
        raced = true;
        exec(f.directory, "git", "clone", "-b", "main", f.origin, competitor);
        exec(competitor, "git", "config", "user.name", "Competitor");
        exec(
          competitor,
          "git",
          "config",
          "user.email",
          "competitor@example.test",
        );
        writeFileSync(join(competitor, "README.md"), "newer\n");
        exec(competitor, "git", "add", "README.md");
        exec(
          competitor,
          "git",
          "-c",
          "commit.gpgsign=false",
          "commit",
          "-m",
          "docs: concurrent",
        );
        exec(competitor, "git", "push", "origin", "main");
      }

      return exec(cwd, file, ...args);
    };

    await assert.rejects(
      releaseMain(f.source, expected, () => null, command),
      /failed/,
    );
    assert.ok(raced);
    assert.notEqual(
      f.git("rev-parse", "origin/main"),
      f.git("rev-parse", "HEAD"),
    );
    assert.equal(
      exec(f.directory, "git", "--git-dir", f.origin, "tag", "-l", "v0.1.0"),
      "",
    );
  } finally {
    f.cleanup();
  }
});

test("release lookup consumes unfiltered pages and refuses duplicate tags and failed reads", async (t) => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const match = hostRelease({ id: 1, tag_name: "v0.1.0", draft: false });
    for (const scenario of [
      {
        name: "later published release",
        pages: [
          { count: 100, releases: [] },
          { count: 1, releases: [match] },
        ],
        expected: [1, 2],
      },
      {
        name: "full final page",
        pages: [
          { count: 100, releases: [match] },
          { count: 0, releases: [] },
        ],
        expected: [1, 2],
      },
      {
        name: "absent across pages",
        pages: [
          { count: 100, releases: [] },
          { count: 0, releases: [] },
        ],
        expected: [1, 2],
        error: /release creation reached/,
      },
      {
        name: "duplicate on later page",
        pages: [
          { count: 100, releases: [match] },
          { count: 100, releases: [match] },
        ],
        expected: [1, 2],
        error: /Multiple GitHub releases/,
      },
      {
        name: "duplicate on same page",
        pages: [{ count: 2, releases: [match, match] }],
        expected: [1],
        error: /Multiple GitHub releases/,
      },
      {
        name: "malformed page",
        pages: [],
        expected: [1],
        error: /JSON/,
        malformed: true,
      },
      {
        name: "failed later page",
        pages: [{ count: 100, releases: [] }],
        expected: [1, 2],
        error: /subprocess failed/,
        failed: true,
      },
    ])
      await t.test(scenario.name, () => {
        const requested: number[] = [];

        const command: Command = (file, args, cwd = f.source) => {
          if (file === "gh" && args[0] === "api") {
            assert.equal(args.length, 4);
            assert.equal(args[2], "--jq");
            assert.equal(
              args[3],
              '{count: length, releases: [.[] | select(.tag_name == "v0.1.0") | {id, tag_name, draft, prerelease, immutable, published_at, assets: [.assets[] | {id, name, state, size, digest}]}]}',
            );
            const endpoint = args[1];
            assert.ok(endpoint);
            const url = new URL(endpoint, "https://example.test");
            assert.equal(url.searchParams.get("per_page"), "100");
            const page = Number(url.searchParams.get("page"));
            requested.push(page);
            if (scenario.failed && page === 2)
              throw new Error("subprocess failed");

            return scenario.malformed
              ? "{broken"
              : JSON.stringify(scenario.pages[page - 1]);
          }
          if (
            file === "gh" &&
            args[0] === "release" &&
            args[1] === "create" &&
            scenario.name === "absent across pages"
          )
            throw new Error("release creation reached");
          assert.notEqual(
            file,
            "gh",
            "lookup failures must not mutate releases",
          );

          return run(file, args, cwd);
        };

        if (scenario.error)
          assert.throws(
            () => publish("v0.1.0", { cwd: f.source, cmd: command }),
            scenario.error,
          );
        else publish("v0.1.0", { cwd: f.source, cmd: command });
        assert.deepEqual(requested, scenario.expected);
      });
  } finally {
    f.cleanup();
  }
});

let openedLab: Promise<Lab> | undefined;

const sharedLab = () => (openedLab ??= publicationLab());

after(async () => (await openedLab)?.f.cleanup());

test("native publication freezes a verified draft and replaces its intent with a candidate record", async (t) => {
  const { identity, provenance, setup } = await sharedLab();
  const held = "--prerelease --latest=false";
  for (const [promotionGate, status, flags] of [
    [undefined, "held_prerelease", held],
    ["", "held_prerelease", held],
    ["true", "held_prerelease", held],
    ["anything-else", "held_prerelease", held],
    ["FALSE", "held_prerelease", held],
    ["false", "bypassed_latest", "--latest"],
  ] as const)
    await t.test(`gate ${promotionGate}`, () => {
      const p = setup();
      const result = p.publish({ promotionGate });
      assert.deepEqual(p.host.log, [
        "upload v0.1.0 --clobber",
        "state v0.1.0: publish_pending",
        `edit v0.1.0 --draft=false ${flags}`,
        `state v0.1.0: ${status}`,
      ]);
      assert.deepEqual(result, {
        promotion_gate_bypassed: status === "bypassed_latest",
        viewer_sync_needed: status === "bypassed_latest",
        request_id: requestIds[0],
        release_id: 7,
        published_immutable: false,
        already_promoted: false,
      });
      assert.equal(p.release.assets.length, 11);
      assert.deepEqual(p.host.state.files(), {
        [candidatePath]: {
          schema_version: 1,
          kind: "candidate_publication",
          repository: "vulcancodehq/foreman",
          tag: releaseTag,
          version: "0.1.0",
          ...identity,
          request_id: requestIds[0],
          published_at: at(10).toISOString(),
          expires_at: at(58).toISOString(),
          status,
          release_id: 7,
          immutable: false,
          publisher: candidatePublisher,
          build_provenance: provenance,
          baseline_transition: noBaseline,
          assets: assetRecords(p.host, releaseTag),
        },
      });
    });
});

test("a candidate record binds the latest release as its baseline", async (t) => {
  const { setup } = await sharedLab();
  for (const [immutable, mode] of [
    [true, "immutable"],
    [false, "last_mutable_baseline"],
  ] as const)
    await t.test(mode, () => {
      const p = setup({
        edited: (release) => (release.immutable = immutable),
      });
      const baseline = addBaseline(p, { immutable });
      const assets = assetRecords(p.host, baselineTag);
      for (const asset of baseline.assets) asset.digest = null;
      assert.equal(p.publish().published_immutable, immutable);
      assert.partialDeepStrictEqual(p.candidate(), {
        immutable,
        baseline_transition: {
          mode,
          tag: baselineTag,
          release_id: 5,
          immutable,
          peeled_commit_sha: "d".repeat(40),
          assets,
        },
      });
    });
});

function refuseDraft(p: Publication, log: string[], error = /./) {
  const records = p.host.state.files();
  assert.throws(() => p.publish(), error);
  assert.deepEqual(p.host.log, log);
  assert.deepEqual(p.host.state.files(), records);
}

test("native publication refuses a draft without its trusted record before any write", async (t) => {
  const { setup } = await sharedLab();
  for (const [name, change] of Object.entries(untrustedDrafts))
    await t.test(name, () => {
      const p = setup();
      change(p);
      refuseDraft(p, [], /draft record/);
      assert.equal(p.release.draft, true);
    });
  const published = setup();
  published.publish();
  const candidate = parseCandidatePublication(published.candidate());
  const conflicting = setup();
  conflicting.setState(({ draft }) => ({ draft, candidate }));
  refuseDraft(conflicting, [], /already has a candidate/);
  assert.equal(conflicting.release.draft, true);
});

test("native publication refuses to freeze an unverified draft", async (t) => {
  const { setup } = await sharedLab();
  const uploaded = ["upload v0.1.0 --clobber"];
  for (const [name, faults] of Object.entries(draftFaults))
    await t.test(name, () => refuseDraft(setup(faults), uploaded));
  for (const [name, change] of Object.entries(replacedDistributions))
    await t.test(`replaced ${name}`, () => {
      const p = setup();
      change(p);
      refuseDraft(p, uploaded, /draft record|Invalid checksum/);
      assert.equal(p.release.draft, true);
    });
  for (const name of assetNames.distribution)
    await t.test(`recorded hash of ${name}`, () => {
      const p = setup();
      changeRecordedHash("distribution_assets", name)(p);
      refuseDraft(p, uploaded, /differs from its draft record/);
      assert.equal(p.release.draft, true);
    });
  const moved = setup();
  moved.host.tags.set(releaseTag, { type: "tag", sha: "9".repeat(40) });
  assert.throws(() => moved.publish(), /not the verified signed tag/);
  assert.deepEqual(moved.host.log, [
    ...uploaded,
    "state v0.1.0: publish_pending",
  ]);
  assert.equal(moved.release.draft, true);
  assert.deepEqual(Object.keys(moved.host.state.files()), [draftPath]);
});

test("native publication refuses an incomplete or newer baseline", async (t) => {
  const { setup } = await sharedLab();
  const uploaded = ["upload v0.1.0 --clobber"];
  for (const [name, change] of Object.entries({
    empty: () => [],
    "missing one target": (assets: HostAsset[]) =>
      assets.filter(({ name }) => !name.includes("aarch64-unknown-linux")),
    "incomplete upload": ([first, ...rest]: HostAsset[]) =>
      first ? [{ ...first, state: "starter" }, ...rest] : rest,
  }))
    await t.test(name, () => {
      const p = setup();
      const baseline = addBaseline(p);
      baseline.assets = change(baseline.assets);
      refuseDraft(p, uploaded, /inventory of v0\.0\.9/);
    });
  const superseded = setup();
  addBaseline(superseded, { tag_name: "v0.10.0" });
  refuseDraft(superseded, uploaded, /superseded/);
  const ordered = setup();
  addBaseline(ordered, { tag_name: "v0.9.0" });
  const { command } = ordered.host;
  assert.equal(resolveBaseline(command, "v0.10.0").tag, "v0.9.0");
  assert.throws(() => resolveBaseline(command, "v0.8.10"), /superseded/);
});

test("native publication keeps a draft record that changed while it published", async () => {
  const { setup } = await sharedLab();
  const faults: HostFaults = {};
  const p = setup(faults);
  const changed = { ...p.draft, updated_at: at(2).toISOString() };
  faults.edited = () => p.setState(withDraft(changed));
  assert.throws(() => p.publish(), /changed during publication/);
  assert.deepEqual(p.host.state.files(), { [draftPath]: changed });
});

test("native publication trusts only the release key pinned in its own checkout", async (t) => {
  const { f, identity, provenance, setup } = await sharedLab();

  t.after(() =>
    f.git("update-ref", `refs/tags/${releaseTag}`, identity.tag_object_sha),
  );

  const p = setup();
  const { command: cmd } = p.host;
  const otherTree = { ...provenance, mirror_tree_sha: "b".repeat(40) };
  const source = { mode: "build", dir: p.dir, provenance: otherTree } as const;
  assert.throws(() => p.publish({ source }), /tree/);
  assert.deepEqual(p.host.log, []);

  const tag = "v0.1.1";
  const elsewhere = alternateRelease(f, tag);
  assert.equal(
    verifySignedTag(elsewhere, tag, run).release_commit_sha,
    f.git("rev-parse", `${tag}^{commit}`),
  );
  assert.throws(() => p.publish({ tag, cmd }), /verify-tag/);
  assert.deepEqual(p.host.log, []);

  const commit = identity.release_commit_sha;
  f.git("tag", "-f", "-a", "-m", "unsigned", releaseTag, commit);
  assert.throws(() => p.publish({ cmd }), /verify-tag/);
  assert.deepEqual(p.host.log, []);

  p.host.catalog.releases.length = 0;
  assert.throws(() => p.publish(), /No GitHub release/);
});

test("retrying a published release leaves it untouched and renews only a held request", async (t) => {
  const { setup } = await sharedLab();
  for (const mode of ["build", "reauthorize"] as const)
    for (const promoted of [false, true])
      for (const promotionGate of [undefined, "false"])
        await t.test(`${mode}, ${promoted}, gate ${promotionGate}`, () => {
          const p = setup();
          addBaseline(p);
          p.publish();
          const first = jsonRecord(p.candidate());
          if (promoted) p.host.catalog.promote(releaseTag);
          for (const asset of p.release.assets) asset.digest = null;
          const release = structuredClone(p.release);
          p.clock.hour = 100;
          if (mode === "reauthorize") rmSync(p.dir, { recursive: true });
          const result = p.publish({
            promotionGate,
            ...(mode === "reauthorize" ? { source: reauthorize } : {}),
          });
          const renewed = !promoted && promotionGate === undefined;
          assert.deepEqual(
            p.host.log,
            renewed ? ["state v0.1.0: held_prerelease"] : [],
          );
          assert.deepEqual(p.release, release);
          assert.deepEqual(result, {
            promotion_gate_bypassed: !renewed,
            viewer_sync_needed: false,
            request_id: requestIds[renewed ? 1 : 0],
            release_id: 7,
            published_immutable: false,
            already_promoted: promoted,
          });
          assert.deepEqual(p.host.state.files(), {
            [candidatePath]: renewed
              ? {
                  ...first,
                  request_id: requestIds[1],
                  expires_at: at(148).toISOString(),
                }
              : first,
          });
        });
});

function refusePublished(
  p: Publication,
  source?: PublicationSource,
  error = /./,
) {
  const records = p.host.state.files();
  assert.throws(() => p.publish(source ? { source } : {}), error);
  assert.deepEqual(p.host.log, []);
  assert.deepEqual(p.host.state.files(), records);
}

test("a published release that drifted from its record or build is refused without writes", async (t) => {
  const { setup } = await sharedLab();

  const published = () => {
    const p = setup();
    addBaseline(p);
    p.publish();

    return p;
  };

  for (const [name, change] of Object.entries({
    ...driftedReleases,
    ...changedBaselines,
    ...movedBaselines,
    immutability: ({ release }: Publication) => {
      release.immutable = true;
    },
  }))
    await t.test(name, () => {
      const p = published();
      change(p);
      refusePublished(p);
      refusePublished(p, reauthorize);
    });
  for (const [name, change] of Object.entries(driftedBuilds))
    await t.test(name, () => {
      const p = published();
      change(p);
      refusePublished(p, undefined, /release a new version/);
    });

  await t.test("bytes changed where GitHub reports no digest", () => {
    const p = published();
    for (const asset of p.release.assets) asset.digest = null;
    p.host.catalog.contents.set(
      `${releaseTag}/foreman.rb`,
      Buffer.from("foreman.py"),
    );
    refusePublished(p, reauthorize, /candidate record/);
  });
});

test("reauthorization requires a published release with a candidate record", async () => {
  const { setup } = await sharedLab();
  const draft = setup();
  refusePublished(draft, reauthorize, /still a draft/);
  const unrecorded = setup();
  unrecorded.publish();
  unrecorded.setState(({ draft }) => ({ draft, candidate: null }));
  refusePublished(unrecorded, reauthorize, /no candidate record/);
});

/** Publishes against a baseline, then loses the write of the candidate record. */
function interruptedPublication(
  { setup }: Lab,
  promotionGate?: string,
): Publication {
  const faults: HostFaults = {};
  const p = setup(faults);
  addBaseline(p);
  faults.edited = () => {
    faults.beforeWrite = () => {
      throw new Error("HTTP 502");
    };
  };
  assert.throws(() => p.publish({ promotionGate }), /502/);
  assert.equal(p.release.draft, false);
  assert.deepEqual(Object.keys(p.host.state.files()), [draftPath]);
  faults.beforeWrite = undefined;

  return p;
}

test("a retry recovers a lost candidate record from the evidence saved before publication", async (t) => {
  const lab = await sharedLab();
  for (const [promotionGate, status] of [
    [undefined, "held_prerelease"],
    ["false", "bypassed_latest"],
  ] as const)
    await t.test(status, () => {
      const p = interruptedPublication(lab, promotionGate);
      const baseline = assetRecords(p.host, baselineTag);
      const provenance = mirrorProvenance(lab.identity.tree_sha, 43);
      const result = p.publish({
        promotionGate,
        source: { mode: "build", dir: p.dir, provenance },
      });
      assert.equal(result.viewer_sync_needed, status === "bypassed_latest");
      assert.deepEqual(p.host.log, [`state v0.1.0: ${status}`]);
      assert.deepEqual(Object.keys(p.host.state.files()), [candidatePath]);
      assert.partialDeepStrictEqual(p.candidate(), {
        status,
        request_id: requestIds[1],
        build_provenance: lab.provenance,
        assets: assetRecords(p.host, releaseTag),
        baseline_transition: { release_id: 5, assets: baseline },
      });
    });

  await t.test("held candidate promoted before recovery", () => {
    const p = interruptedPublication(lab);
    p.host.catalog.promote(releaseTag);
    const result = p.publish();
    assert.equal(result.already_promoted, true);
    assert.equal(result.viewer_sync_needed, false);
    assert.partialDeepStrictEqual(p.candidate(), {
      status: "held_prerelease",
      baseline_transition: { release_id: 5 },
    });
  });

  await t.test("first release without a baseline", () => {
    const faults: HostFaults = {};
    const p = lab.setup(faults);
    faults.edited = () => {
      throw new Error("connection lost");
    };
    assert.throws(() => p.publish({ promotionGate: "false" }), /lost/);
    p.publish({ promotionGate: "false" });
    assert.partialDeepStrictEqual(p.candidate(), {
      status: "bypassed_latest",
      baseline_transition: noBaseline,
    });
  });
});

test("a retry refuses to recover a candidate from missing or contradicted evidence", async (t) => {
  const lab = await sharedLab();
  const [native = ""] = assetNames.native;
  const [archive = ""] = assetNames.distribution;
  const contradictions: Record<string, (p: Publication) => void> = {
    ...untrustedDrafts,
    ...replacedDistributions,
    ...driftedReleases,
    ...changedBaselines,
    "recorded native hash": changeRecordedHash("assets", native),
    "recorded archive hash": changeRecordedHash("assets", archive),
    "recorded distribution hash": changeRecordedHash(
      "distribution_assets",
      archive,
    ),
  };
  for (const [name, change] of Object.entries({
    ...contradictions,
    ...movedBaselines,
  }))
    await t.test(name, () => {
      const p = interruptedPublication(lab);
      change(p);
      refusePublished(p);
    });
  for (const [name, change] of Object.entries({
    ...contradictions,
    "baseline recreated under its tag": ({ host }: Publication) => {
      host.catalog.find(baselineTag).id = 6;
    },
    "demoted release": ({ release }: Publication) => {
      release.prerelease = true;
    },
  }))
    await t.test(`gate off, ${name}`, () => {
      const p = interruptedPublication(lab, "false");
      change(p);
      refusePublished(p);
    });
  for (const promotionGate of [undefined, "false"]) {
    const p = interruptedPublication(lab, promotionGate);
    p.setState(withDraft(p.draft));
    refusePublished(p, undefined, /without recorded evidence/);
  }
  const changed = interruptedPublication(lab);
  driftedBuilds["native bytes without a published digest"]?.(changed);
  refusePublished(changed, undefined, /release a new version/);
});

test("a draft interrupted before publication resumes and replaces its evidence", async () => {
  const lab = await sharedLab();
  const faults: HostFaults = {};
  const p = lab.setup(faults);
  faults.editing = () => {
    throw new Error("runner lost");
  };
  assert.throws(() => p.publish(), /runner lost/);
  assert.equal(p.release.draft, true);
  assert.partialDeepStrictEqual(p.host.state.files()[draftPath], {
    ...p.draft,
    status: "publish_pending",
    updated_at: at(10).toISOString(),
    bypassed: false,
    baseline_transition: noBaseline,
    build_provenance: lab.provenance,
  });
  const [archive = ""] = assetNames.distribution;
  const tampered = lab.setup(faults);
  assert.throws(() => tampered.publish(), /runner lost/);
  faults.editing = undefined;
  changeRecordedHash("distribution_assets", archive)(tampered);
  refuseDraft(tampered, ["upload v0.1.0 --clobber"], /its draft record/);

  addBaseline(p);
  const provenance = mirrorProvenance(lab.identity.tree_sha, 43);
  p.publish({ source: { mode: "build", dir: p.dir, provenance } });
  assert.deepEqual(p.host.log, [
    "upload v0.1.0 --clobber",
    "state v0.1.0: publish_pending",
    "edit v0.1.0 --draft=false --prerelease --latest=false",
    "state v0.1.0: held_prerelease",
  ]);
  assert.deepEqual(Object.keys(p.host.state.files()), [candidatePath]);
  assert.partialDeepStrictEqual(p.candidate(), {
    build_provenance: provenance,
    assets: assetRecords(p.host, releaseTag),
    baseline_transition: { release_id: 5 },
  });
});

test("release state replaces both records of a tag in one commit and skips unchanged state", async () => {
  const { setup } = await sharedLab();
  const { draft, publish, candidate: recorded } = setup();
  publish();
  const candidate = parseCandidatePublication(recorded());
  const { command, state } = releaseHost();
  const { read, update } = releaseStateStore(command);
  const other = pendingDraft(draft, "0.0.8");
  assert.deepEqual(read(releaseTag), { draft: null, candidate: null });
  update(other.tag, withDraft(other));
  update(releaseTag, withDraft(draft));
  assert.equal(state.commits.size, 2);
  assert.deepEqual(read(releaseTag), { draft, candidate: null });
  update(releaseTag, () => ({ draft: null, candidate }));
  update(releaseTag, (current) => current);
  assert.equal(state.commits.size, 3);
  assert.deepEqual(state.files(), {
    "drafts/v0.0.8.json": other,
    [candidatePath]: candidate,
  });
  assert.throws(() => update("v0.0.7", withDraft(draft)), /another tag/);
});

function racedStore(draft: DraftIntentRecord, message: string, races: number) {
  const faults: HostFaults = {};
  const { command, state } = releaseHost(faults);
  const { update } = releaseStateStore(command);
  let refWrites = 0;

  const beforeWrite = (endpoint: string) => {
    if (!endpoint.includes("refs")) return;
    refWrites++;
    if (refWrites > races) {
      if (races > 0) return;
      throw new Error(message);
    }
    faults.beforeWrite = undefined;
    const other = pendingDraft(draft, `0.0.${refWrites}`);
    update(other.tag, withDraft(other));
    faults.beforeWrite = beforeWrite;
    throw new Error(message);
  };

  return {
    state,
    update,
    start: () => (faults.beforeWrite = beforeWrite),
    refWrites: () => refWrites,
  };
}

test("release state retries a rejected ref write only after another writer moved the ref", async (t) => {
  const { draft } = (await sharedLab()).setup();
  for (const status of [409, 422])
    for (const existing of [true, false])
      await t.test(`HTTP ${status}, existing ref ${existing}`, () => {
        const store = racedStore(draft, `refused (HTTP ${status})`, 2);
        const earlier = pendingDraft(draft, "0.0.9");
        if (existing) store.update(earlier.tag, withDraft(earlier));
        store.start();
        store.update(releaseTag, withDraft(draft));
        assert.equal(store.refWrites(), 3);
        assert.deepEqual(
          Object.keys(store.state.files()).sort(),
          [
            "drafts/v0.0.1.json",
            "drafts/v0.0.2.json",
            ...(existing ? ["drafts/v0.0.9.json"] : []),
            draftPath,
          ].sort(),
        );
      });
  for (const [message, races, attempts] of [
    ["Update is not a fast forward (HTTP 422)", 0, 1],
    ["Conflict (HTTP 409)", 0, 1],
    ["Resource not accessible by integration (HTTP 403)", 1, 1],
    ["Conflict (HTTP 409)", 9, 5],
  ] as const)
    await t.test(`${message}, ${races} races`, () => {
      const store = racedStore(draft, message, races);
      store.start();
      assert.throws(() => store.update(releaseTag, withDraft(draft)));
      assert.equal(store.refWrites(), attempts);
      assert.equal(store.state.files()[draftPath], undefined);
    });
});

test("release records refuse unknown fields, foreign identities and inconsistent contents", async () => {
  const { provenance, setup } = await sharedLab();
  const p = setup();
  const { draft } = p;
  addBaseline(p);
  p.publish();
  const candidate = parseCandidatePublication(p.candidate());
  const [asset, ...assets] = candidate.assets;
  const baseline = candidate.baseline_transition;
  const build = { ...provenance, mirror_tree_sha: "b".repeat(40) };
  for (const change of [
    { note: "unknown" },
    { schema_version: 2 },
    { kind: "draft_intent" },
    { repository: "vulcancodehq/other" },
    { version: "0.1.1" },
    { tree_sha: "abc123" },
    { request_id: "00000000-0000-1000-8000-000000000001" },
    { expires_at: at(9).toISOString() },
    { expires_at: "2027-02-31T00:00:00.000Z" },
    { status: "published" },
    { release_id: 0 },
    { assets },
    { assets: [...assets, asset] },
    { assets: [{ ...asset, sha256: "beef" }, ...assets] },
    { assets: [{ ...asset, note: "unknown" }, ...assets] },
    { publisher: { ...candidatePublisher, event: "pull_request" } },
    { build_provenance: build },
    { build_provenance: { ...provenance, artifacts: [] } },
    { build_provenance: { ...provenance, mirror_run_attempt: 2 } },
    { build_provenance: { ...provenance, mirror_run_head_sha: "beef" } },
    { build_provenance: { ...provenance, mirror_run_head_sha: null } },
    { baseline_transition: { ...baseline, assets: [] } },
    { baseline_transition: { ...baseline, assets: baseline.assets.slice(1) } },
    { baseline_transition: { ...baseline, mode: "immutable" } },
    { baseline_transition: { ...baseline, mode: "none" } },
  ])
    assert.throws(
      () => parseCandidatePublication({ ...candidate, ...change }),
      JSON.stringify(change),
    );
  for (const change of [
    { distribution_assets: [] },
    { release_id: null },
    { status: "draft_pending" },
    { publisher: { ...publisherRun, workflow: "CI" } },
  ])
    assert.throws(
      () => parseDraftIntent({ ...draft, ...change }),
      JSON.stringify(change),
    );
});

test("release records keep the optional commit of the public build run", async () => {
  const { provenance, setup } = await sharedLab();
  const p = setup();
  p.publish();
  const candidate = parseCandidatePublication(p.candidate());
  const pending = {
    ...p.draft,
    status: "publish_pending",
    bypassed: false,
    assets: candidate.assets,
    baseline_transition: candidate.baseline_transition,
  };
  for (const build_provenance of [
    provenance,
    { ...provenance, mirror_run_head_sha: "f".repeat(40) },
  ]) {
    assert.deepEqual(parseBuildProvenance(build_provenance), build_provenance);
    for (const [parse, record] of [
      [parseCandidatePublication, { ...candidate, build_provenance }],
      [parseDraftIntent, { ...pending, build_provenance }],
    ] as const)
      assert.deepEqual(parse(record), record);
  }
});

test("publication evidence refuses incomplete or malformed snapshots", async () => {
  const { provenance, setup } = await sharedLab();
  const p = setup();
  addBaseline(p);
  p.publish();
  const { draft } = p;
  const candidate = parseCandidatePublication(p.candidate());
  const pending = {
    ...draft,
    status: "publish_pending",
    bypassed: false,
    assets: candidate.assets,
    baseline_transition: candidate.baseline_transition,
    build_provenance: provenance,
  };
  assert.deepEqual(parseDraftIntent(pending), pending);
  for (const change of [
    { bypassed: "false" },
    { assets: candidate.assets.slice(1) },
    { baseline_transition: null },
    { build_provenance: { ...provenance, artifacts: [] } },
    { status: "draft_ready" },
  ])
    assert.throws(
      () => parseDraftIntent({ ...pending, ...change }),
      JSON.stringify(change),
    );
});

function workflowStep(file: string, job: string, id: string): string {
  const path = new URL(`../.github/workflows/${file}`, import.meta.url);
  const workflow = parseDocument(readFileSync(path, "utf8"));
  const index = stepNames(workflow, job).indexOf(id);
  const script: unknown = workflow.getIn(["jobs", job, "steps", index, "run"]);
  assert.ok(typeof script === "string");

  return script;
}

function stepNames(workflow: ReturnType<typeof parseDocument>, job: string) {
  const steps: unknown = workflow.getIn(["jobs", job, "steps"]);
  assert.ok(isSeq(steps));

  return steps.items.map((step) =>
    isMap(step) ? String(step.get("id") ?? step.get("name")) : "",
  );
}

function stepArguments(script: string, env: NodeJS.ProcessEnv): string[] {
  const stub = `node() { printf '%s\\n' "$@"; }; gh() { printf '%s\\n' "$@"; }; cd() { :; }; sha256sum() { :; };\n`;
  const result = spawnSync("/bin/bash", ["-c", stub + script], {
    encoding: "utf8",
    env: { PATH: process.env.PATH, ...env },
  });
  assert.equal(result.status, 0, result.stderr);

  return result.stdout.trim().split("\n");
}

test("the public build is titled by its tag, checks it out and caches each target", () => {
  const path = new URL(
    "../.github/workflows/build-binaries.yml",
    import.meta.url,
  );
  const workflow = parseDocument(readFileSync(path, "utf8"));
  assert.partialDeepStrictEqual(workflow.toJS(), {
    "run-name": mirrorBuildTitle("${{ inputs.tag }}"),
    jobs: {
      build: {
        steps: [
          { id: "release", env: { tag: "${{ inputs.tag }}" } },
          { with: { "persist-credentials": false } },
          {
            uses: "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0",
            with: {
              key: "release-${{ matrix.target }}",
              "cache-on-failure": false,
            },
          },
        ],
      },
    },
  });
});

test("the download of a public build expects the commit of the synced run", () => {
  const path = new URL(
    "../.github/workflows/release-binaries.yml",
    import.meta.url,
  );
  const workflow = parseDocument(readFileSync(path, "utf8"));
  const name = "Download verified mirror artifacts";
  const step = stepNames(workflow, "publish").indexOf(name);
  assert.equal(
    workflow.getIn(["jobs", "mirror-build", "outputs", "mirror_run_head_sha"]),
    "${{ steps.sync.outputs.mirror_run_head_sha }}",
  );
  assert.equal(
    workflow.getIn(
      `jobs.publish.steps.${step}.env.MIRROR_RUN_HEAD_SHA`.split("."),
    ),
    "${{ needs.mirror-build.outputs.mirror_run_head_sha }}",
  );
  const args = stepArguments(
    workflowStep("release-binaries.yml", "publish", name),
    { MIRROR_TAG_SHA: "tag-sha", MIRROR_RUN_HEAD_SHA: "run-sha" },
  );
  assert.equal(args[args.indexOf("--expected-sha") + 1], "tag-sha");
  assert.equal(args[args.indexOf("--expected-run-sha") + 1], "run-sha");
});

type JobResult = "success" | "failure" | "cancelled" | "skipped";

/** Evaluates a job's `if` the way GitHub does for the operators this workflow uses. */
function jobRuns(
  workflow: ReturnType<typeof parseDocument>,
  job: string,
  context: Record<string, unknown>,
): boolean {
  const condition: unknown = workflow.getIn(["jobs", job, "if"]);
  assert.ok(typeof condition === "string");
  const expression = condition
    .replace(/^\$\{\{ (.*) \}\}$/, "$1")
    .replace(/\bneeds\.([\w-]+)/g, 'needs["$1"]');
  const result: unknown = runInNewContext(expression, {
    cancelled: () => false,
    vars: {},
    ...context,
  });
  assert.ok(typeof result === "boolean", expression);

  return result;
}

const releaseWorkflow = () =>
  parseDocument(
    readFileSync(
      new URL("../.github/workflows/release-binaries.yml", import.meta.url),
      "utf8",
    ),
  );

test("native publication runs trusted main scripts against a tag fetched as data", () => {
  const onMain =
    "github.repository == 'vulcancodehq/foreman' && github.ref == 'refs/heads/main' && ";
  const workflow = releaseWorkflow();
  for (const job of ["mirror-build", "build", "publish"]) {
    const condition = workflow.getIn(["jobs", job, "if"]);
    assert.ok(typeof condition === "string" && condition.includes(onMain), job);
  }
  for (const job of ["mirror-build", "publish"]) {
    const steps = workflow.getIn(["jobs", job, "steps"]);
    assert.ok(isSeq(steps));
    const [checkout, ...others] = steps.items.filter(
      (step) =>
        isMap(step) && String(step.get("uses")).startsWith("actions/checkout"),
    );
    assert.ok(isMap(checkout) && others.length === 0);
    assert.equal(checkout.getIn(["with", "fetch-depth"]), 0);
    assert.equal(checkout.getIn(["with", "ref"]), undefined);
    assert.equal(
      checkout.getIn(["with", "persist-credentials"]),
      job === "mirror-build" ? false : undefined,
    );
  }
  const buildSteps = workflow.getIn(["jobs", "build", "steps"]);
  assert.ok(isSeq(buildSteps));
  const [buildCheckout, ...otherBuildCheckouts] = buildSteps.items.filter(
    (step) =>
      isMap(step) && String(step.get("uses")).startsWith("actions/checkout"),
  );
  assert.ok(isMap(buildCheckout) && otherBuildCheckouts.length === 0);
  assert.equal(buildCheckout.getIn(["with", "persist-credentials"]), false);
  const names = stepNames(workflow, "publish");
  const verified = names.indexOf("tag");
  assert.ok(verified > 0);
  for (const later of [
    "Download verified mirror artifacts",
    "Verify checksums and render release metadata",
    "publish",
  ])
    assert.ok(names.indexOf(later) > verified, later);
  const metadata = stepArguments(
    workflowStep(
      "release-binaries.yml",
      "publish",
      "Verify checksums and render release metadata",
    ),
    { VERSION: "1.2.3", RUNNER_TEMP: "/runner" },
  );
  assert.equal(
    metadata[metadata.indexOf("--repo-root") + 1],
    "/runner/release-tag",
  );
  assert.equal(
    metadata[metadata.indexOf("--template") + 1],
    "/runner/release-tag/packaging/homebrew/foreman.rb.tmpl",
  );
});

test("native publication names its source and exposes its outputs", () => {
  const script = workflowStep("release-binaries.yml", "publish", "publish");
  for (const [MIRROR_BUILD, REAUTHORIZE_ONLY, source] of [
    [
      "success",
      "",
      ["--dir", "dist-native", "--provenance", "/runner/build-provenance.json"],
    ],
    ["skipped", "false", ["--dir", "dist-native", "--local-fallback"]],
    ["skipped", "true", ["--reauthorize"]],
  ] as const)
    assert.deepEqual(
      stepArguments(script, {
        TAG: "v1.2.3",
        RUNNER_TEMP: "/runner",
        MIRROR_BUILD,
        REAUTHORIZE_ONLY,
      }),
      ["scripts/packaging/publish-release.ts", "--tag", "v1.2.3", ...source],
    );
  const workflow = releaseWorkflow();
  assert.partialDeepStrictEqual(workflow.toJS(), {
    on: {
      workflow_dispatch: {
        inputs: {
          reauthorize_only: {
            type: "boolean",
            required: false,
            default: false,
          },
        },
      },
    },
  });
  for (const output of [
    "promotion_gate_bypassed",
    "viewer_sync_needed",
    "already_promoted",
    "request_id",
  ] satisfies (keyof PublicationResult)[]) {
    assert.equal(
      workflow.getIn(["jobs", "publish", "outputs", output]),
      `\${{ steps.publish.outputs.${output} }}`,
    );
    assert.equal(
      workflow.getIn(["on", "workflow_call", "outputs", output, "value"]),
      `\${{ jobs.publish.outputs.${output} }}`,
    );
  }
});

const standaloneRun = {
  repository: "vulcancodehq/foreman",
  ref: "refs/heads/main",
  event_name: "workflow_dispatch",
  workflow_ref:
    "vulcancodehq/foreman/.github/workflows/release-binaries.yml@refs/heads/main",
};
const calledRun = {
  ...standaloneRun,
  workflow_ref:
    "vulcancodehq/foreman/.github/workflows/release.yml@refs/heads/main",
};

test("a standalone renewal skips both builds and dispatches its request once", () => {
  const workflow = releaseWorkflow();
  const inputs = { reauthorize_only: true, local_fallback: false };
  const github = standaloneRun;
  for (const job of ["mirror-build", "build"])
    assert.equal(jobRuns(workflow, job, { github, inputs }), false, job);
  const skipped = { result: "skipped" };
  const builds = { "mirror-build": skipped, build: skipped };
  assert.ok(jobRuns(workflow, "publish", { github, inputs, needs: builds }));

  const dispatches = (
    run: typeof standaloneRun,
    result: JobResult = "success",
    outputs: Record<string, string> = {},
  ) =>
    jobRuns(workflow, "dispatch-verification", {
      github: run,
      inputs,
      needs: {
        publish: {
          result,
          outputs: {
            promotion_gate_bypassed: "false",
            already_promoted: "false",
            request_id: requestIds[1],
            ...outputs,
          },
        },
      },
    });

  assert.ok(dispatches(standaloneRun));
  assert.equal(dispatches(calledRun), false);
  for (const change of [
    { ref: "refs/heads/feature" },
    { repository: "vulcancodehq/foreman-public" },
  ])
    assert.equal(dispatches({ ...standaloneRun, ...change }), false);
  for (const result of ["failure", "cancelled", "skipped"] as const)
    assert.equal(dispatches(standaloneRun, result), false);
  for (const [output, value] of [
    ["promotion_gate_bypassed", "true"],
    ["already_promoted", "true"],
    ["request_id", ""],
  ] as const)
    assert.equal(
      dispatches(standaloneRun, "success", { [output]: value }),
      false,
      output,
    );
});

test("standalone and dispatched releases send the same verification request", () => {
  const name = "Dispatch candidate verification";
  const script = workflowStep(
    "release-binaries.yml",
    "dispatch-verification",
    name,
  );
  assert.equal(
    script,
    workflowStep("release.yml", "dispatch-verification", name),
  );
  assert.partialDeepStrictEqual(releaseWorkflow().toJS(), {
    jobs: {
      "dispatch-verification": {
        needs: "publish",
        environment: "release",
        "runs-on": "ubuntu-24.04",
        permissions: { contents: "read" },
        steps: [
          {
            uses: "actions/create-github-app-token@bcd2ba49218906704ab6c1aa796996da409d3eb1",
            with: {
              "client-id": "${{ vars.RELEASE_APP_CLIENT_ID }}",
              "private-key": "${{ secrets.RELEASE_APP_PRIVATE_KEY }}",
              repositories: "foreman-sandbox",
              "permission-contents": "write",
            },
          },
          {
            env: {
              GH_TOKEN: "${{ steps.sandbox-token.outputs.token }}",
              TAG: "${{ inputs.tag }}",
              REQUEST_ID: "${{ needs.publish.outputs.request_id }}",
            },
          },
        ],
      },
    },
  });
});

test("a publisher is a release workflow run on main", () => {
  const env = {
    GITHUB_WORKFLOW_REF:
      "vulcancodehq/foreman/.github/workflows/ci.yml@refs/heads/main",
    GITHUB_RUN_ID: "77",
    GITHUB_RUN_ATTEMPT: "2",
    GITHUB_REF: "refs/heads/main",
    GITHUB_SHA: "f".repeat(40),
    GITHUB_EVENT_NAME: "push",
  };
  assert.deepEqual(publisherFromEnv(env), candidatePublisher);
  const path = ".github/workflows";
  for (const file of ["release.yml", "release-binaries.yml"])
    assert.partialDeepStrictEqual(
      publisherFromEnv({
        ...env,
        GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/${path}/${file}@refs/heads/main`,
        GITHUB_EVENT_NAME: "workflow_dispatch",
      }),
      { workflow: `${path}/${file}`, event: "workflow_dispatch" },
    );
  for (const change of [
    { GITHUB_WORKFLOW_REF: undefined },
    { GITHUB_WORKFLOW_REF: `other/foreman/${path}/ci.yml@refs/heads/main` },
    {
      GITHUB_WORKFLOW_REF: `vulcancodehq/foreman-public/${path}/ci.yml@refs/heads/main`,
    },
    {
      GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/${path}/other.yml@refs/heads/main`,
    },
    ...["promote-release.yml", "release-other.yml", "releaseXyml"].map(
      (file) => ({
        GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/${path}/${file}@refs/heads/main`,
      }),
    ),
    {
      GITHUB_WORKFLOW_REF: `vulcancodehq/foreman/${path}/ci.yml@refs/tags/v1.2.3`,
    },
    { GITHUB_REF: "refs/tags/v1.2.3" },
    { GITHUB_EVENT_NAME: "pull_request" },
    { GITHUB_RUN_ID: "" },
    { GITHUB_SHA: "main" },
  ])
    assert.throws(
      () => publisherFromEnv({ ...env, ...change }),
      JSON.stringify(change),
    );
});

test("build provenance comes from one mirror file or the local fallback", async () => {
  const { f, provenance } = await sharedLab();
  const mirror = join(f.directory, "mirror.json");
  const fallback = join(f.directory, "fallback.json");
  const { workflow, run_id, run_attempt } = candidatePublisher;
  const local = { mode: "local_fallback", workflow, run_id, run_attempt };
  writeFileSync(mirror, JSON.stringify(provenance));
  writeFileSync(fallback, JSON.stringify(local));

  const build = (path: string | undefined, localFallback: boolean) =>
    buildProvenance(candidatePublisher, path, localFallback);

  assert.deepEqual(build(mirror, false), provenance);
  assert.deepEqual(build(undefined, true), local);
  assert.throws(() => build(mirror, true), /exactly one/);
  assert.throws(() => build(undefined, false), /exactly one/);
  assert.throws(() => build(fallback, false), /mirror build/);
});

test("syncCargoWorkspaceVersion updates workspace members in Cargo.toml and Cargo.lock without touching third-party crates", () => {
  const repoRoot = join(import.meta.dirname, "..");
  assert.equal(syncFromRelease, syncCargoWorkspaceVersion);
  const work = mkdtempSync(join(tmpdir(), "foreman-cargo-sync-"));
  try {
    cpSync(join(repoRoot, "Cargo.toml"), join(work, "Cargo.toml"));
    cpSync(join(repoRoot, "Cargo.lock"), join(work, "Cargo.lock"));
    const beforeToml = readFileSync(join(work, "Cargo.toml"), "utf8");
    const members = extractWorkspaceMembers(beforeToml);
    assert.equal(members.length, 26);
    assert.ok(members.includes("crates/foreman-host-config"));
    assert.ok(members.includes("crates/foreman-harness"));
    assert.ok(members.includes("crates/foreman-roles-helper"));
    assert.ok(members.includes("crates/foreman-rundir-helper"));
    assert.ok(members.includes("crates/foreman-pane-bridge"));
    assert.ok(members.includes("crates/vps-observe"));
    for (const member of members) {
      mkdirSync(join(work, member), { recursive: true });
      cpSync(
        join(repoRoot, member, "Cargo.toml"),
        join(work, member, "Cargo.toml"),
      );
    }
    const workspaceVersion =
      /\[workspace\.package\][\s\S]*?version = "(\d+\.\d+\.\d+)"/;
    const currentVersion = workspaceVersion.exec(beforeToml)?.[1];
    assert.ok(currentVersion);
    const nextVersion = `${Number(currentVersion.split(".")[0]) + 1}.0.0`;
    const escapedNext = nextVersion.replaceAll(".", "\\.");
    const beforeLock = readFileSync(join(work, "Cargo.lock"), "utf8");
    const changed = syncCargoWorkspaceVersion(work, nextVersion);
    assert.deepEqual(changed, ["Cargo.toml", "Cargo.lock"]);
    const afterToml = readFileSync(join(work, "Cargo.toml"), "utf8");
    assert.equal(workspaceVersion.exec(afterToml)?.[1], nextVersion);
    const afterLock = readFileSync(join(work, "Cargo.lock"), "utf8");
    const blocks = afterLock
      .split(/(?=^\[\[package\]\]\s*$)/m)
      .filter((block) => block.startsWith("[[package]]"));
    const localBlocks = blocks.filter((block) => !/^source\s*=/m.test(block));
    assert.equal(localBlocks.length, members.length);
    for (const block of localBlocks) {
      assert.match(block, new RegExp(`^version = "${escapedNext}"\\s*$`, "m"));
    }
    const beforeThirdParty = beforeLock
      .split(/(?=^\[\[package\]\]\s*$)/m)
      .filter((block) => /^source\s*=/m.test(block));
    const afterThirdParty = blocks.filter((block) =>
      /^source\s*=/m.test(block),
    );
    assert.deepEqual(afterThirdParty, beforeThirdParty);
    assert.deepEqual(syncCargoWorkspaceVersion(work, nextVersion), []);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});

test("syncCargoWorkspaceVersion fails closed on missing or malformed [workspace.package] version", () => {
  const work = mkdtempSync(join(tmpdir(), "foreman-cargo-bad-"));
  try {
    writeFileSync(join(work, "Cargo.lock"), "version = 4\n");
    const members = '[workspace]\nmembers = ["crates/a"]\n';
    const packageSection = '\n[workspace.package]\nedition = "2024"\n';
    const sections = [
      ["", /Missing \[workspace\.package\]/],
      [packageSection, /Missing \[workspace\.package\] version/],
    ] as const;
    for (const [section, error] of sections) {
      writeFileSync(join(work, "Cargo.toml"), members + section);
      assert.throws(() => syncCargoWorkspaceVersion(work, "1.0.0"), error);
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});

const reviewed = {
  packages: SHIPPED_CARGO_PACKAGES,
  nativeBinaries: NATIVE_BINARIES,
};

test("the binary inventory names exactly the released programs", () => {
  assert.deepEqual([...NATIVE_BINARIES].sort(), [
    "foreman",
    "foreman-brokerd",
    "foreman-coordinatord",
    "foreman-diagd",
    "foreman-pane-bridge",
    "foreman-qad",
    "foreman-relayd",
    "foreman-reviewerd",
    "foremand",
    "pair",
  ]);
  assert.deepEqual(ROOT_HELPERS, [
    "foreman-roles-helper",
    "foreman-rundir-helper",
    "vps-observe",
  ]);
  assert.equal(SHIPPED_CARGO_PACKAGES.length, 13);
  assert.deepEqual(deriveBinaryInventory({ packages: workspace }), {
    packages: SHIPPED_CARGO_PACKAGES,
    nativeBinaries: NATIVE_BINARIES,
  });
});

const without = (name: string) => workspace.filter((pkg) => pkg.name !== name);

const refusedMetadata = [
  [undefined, /./],
  [{}, /Missing packages/],
  [{ packages: [] }, /No package names/],
  [{ packages: [{ name: "a" }] }, /Missing targets/],
  [{ packages: [{ name: "a", targets: [{}] }] }, /Missing kind/],
  [
    { packages: [...workspace, { name: "extra", targets: [] }] },
    /Package extra has no targets/,
  ],
  ...[[], [""], [" "], ["bin "], ["BIN"], [1], [null], ["lib", ""]].map(
    (kind) =>
      [
        {
          packages: [
            ...workspace,
            { name: "extra", targets: [{ name: "extra", kind }] },
          ],
        },
        /Invalid target kind/,
      ] as const,
  ),
  [
    { packages: [...workspace, program("other", "pair")] },
    /Duplicate binary name/,
  ],
  [
    { packages: [...workspace, program("pair-cli", "other")] },
    /Duplicate package name/,
  ],
  [{ packages: without("vps-observe") }, /Root helper vps-observe/],
  [
    {
      packages: [
        ...without("vps-observe"),
        program("vps-observe", "vps-observe", "extra"),
      ],
    },
    /Root helper vps-observe/,
  ],
  [
    {
      packages: [...without("vps-observe"), program("renamed", "vps-observe")],
    },
    /Root helper vps-observe/,
  ],
  [{ packages: without("foreman-e2e") }, /Missing unreleased package/],
] as const;

test("the binary inventory refuses unsafe, ambiguous and incomplete metadata", () => {
  for (const name of [
    "../evil",
    "foo;rm",
    "Foo",
    "foo_bar",
    "-p",
    "$(id)",
    "a b",
    "foo\n",
    "",
  ]) {
    for (const pkg of [program(name, "ok"), program("ok", name)])
      assert.throws(
        () => deriveBinaryInventory({ packages: [...workspace, pkg] }),
        /Invalid (?:package|binary) name/,
        name,
      );
    assert.throws(
      () =>
        parseBinaryInventory({ ...reviewed, nativeBinaries: ["pair", name] }),
      /Invalid native binary name/,
      name,
    );
  }
  for (const [metadata, error] of refusedMetadata)
    assert.throws(() => deriveBinaryInventory(metadata), error);
});

test("the inventory snapshot keeps helpers, unreleased crates and releases apart", () => {
  assert.deepEqual(parseBinaryInventory(reviewed), reviewed);
  assert.deepEqual(readBinaryInventory(), reviewed);
  const { packages, nativeBinaries } = reviewed;
  for (const [change, error] of [
    ...ROOT_HELPERS.flatMap((helper) => [
      [
        { nativeBinaries: [...nativeBinaries, helper] },
        /Root helper listed as a native binary/,
      ] as const,
      [
        { packages: packages.filter((name) => name !== helper) },
        /Missing root helper/,
      ] as const,
    ]),
    ...["foreman-e2e", "foreman-bench"].flatMap((name) => [
      [{ packages: [...packages, name] }, /Unreleased package/] as const,
      [
        { nativeBinaries: [...nativeBinaries, name] },
        /Unreleased package/,
      ] as const,
    ]),
    [{ packages: [...packages, "pair-cli"] }, /Duplicate package/],
    [{ nativeBinaries: [...nativeBinaries, "pair"] }, /Duplicate native/],
    [{ nativeBinaries: [] }, /No native binary names/],
    [{ packages: "pair-cli" }, /Missing packages/],
    [{ packages: undefined }, /Missing packages/],
    [{ extra: [] }, /Unexpected or missing/],
  ] as const)
    assert.throws(
      () => parseBinaryInventory({ ...reviewed, ...change }),
      error,
    );
});

test("a new binary package joins the build and the smoke check", () => {
  const work = mkdtempSync(join(tmpdir(), "foreman-inventory-new-"));

  after(() => rmSync(work, { recursive: true, force: true }));

  const inventory = deriveBinaryInventory({
    packages: [...workspace, program("new-tool-cli", "new-tool")],
  });
  assert.deepEqual(
    inventory.nativeBinaries.filter((name) => !NATIVE_BINARIES.includes(name)),
    ["new-tool"],
  );
  const args = releaseBuildArgs(inventory, "aarch64-apple-darwin");
  assert.equal(args[args.indexOf("new-tool-cli") - 1], "-p");
  for (const name of inventory.nativeBinaries)
    writeFileSync(
      join(work, name),
      name === "foreman"
        ? `#!/bin/sh\n[ "$*" = "--version --json" ] && echo '{"version":"1.2.3"}'\n`
        : `#!/bin/sh\n[ "$*" = --version ] && echo "${name} 1.2.3"\n`,
      { mode: 0o755 },
    );
  smokeCheckBinaries(inventory, work, "1.2.3");
  assert.throws(
    () => smokeCheckBinaries(inventory, work, "1.2.4"),
    /foreman has the wrong version/,
  );
  writeFileSync(join(work, "new-tool"), "#!/bin/sh\necho new-tool 1.2.2\n");
  assert.throws(
    () => smokeCheckBinaries(inventory, work, "1.2.3"),
    /new-tool has the wrong version/,
  );
  rmSync(join(work, "new-tool"));
  assert.throws(() => smokeCheckBinaries(inventory, work, "1.2.3"), /ENOENT/);
});

function inventoryLab() {
  const work = mkdtempSync(join(tmpdir(), "foreman-inventory-cli-"));

  after(() => rmSync(work, { recursive: true, force: true }));

  const metadata = join(work, "metadata.json");
  const recorded = join(work, "args");
  const snapshot = join(work, "scripts/packaging/binary-inventory.json");
  mkdirSync(join(work, "scripts/packaging"), { recursive: true });
  writeFileSync(
    join(work, "cargo"),
    `#!/bin/sh\n[ "$1" = metadata ] && exec cat "${metadata}"\nprintf '%s\\n' "$PWD" "$@" > "${recorded}"\n`,
    { mode: 0o755 },
  );

  return {
    work,
    snapshot,
    /** Runs a packaging script and returns the Cargo command that it reached. */
    run: (packages: unknown, script: string, ...args: string[]) => {
      writeFileSync(metadata, JSON.stringify({ packages }));
      rmSync(recorded, { force: true });
      const { status, stderr } = spawnSync(
        process.execPath,
        [join(import.meta.dirname, "../scripts/packaging", script), ...args],
        {
          encoding: "utf8",
          env: { ...process.env, PATH: `${work}:${process.env.PATH}` },
        },
      );
      const cargo = existsSync(recorded)
        ? readFileSync(recorded, "utf8").trim().split("\n")
        : undefined;

      return { status, stderr, cargo };
    },
  };
}

const TARGET_FLAGS = ["--target", "aarch64-apple-darwin"];
const extended = [...workspace, program("new-tool-cli", "new-tool")];

test("the inventory CLI builds the live workspace and refuses a stale snapshot", () => {
  const { run: runScript } = inventoryLab();

  const build = (packages: unknown, ...flags: string[]) =>
    runScript(
      packages,
      "binary-inventory.ts",
      "build",
      ...TARGET_FLAGS,
      ...flags,
    );

  for (const [result, error] of [
    [build(extended), /is out of date/],
    [build([]), /No package names/],
    [build(workspace, "--version", "1.2.3"), /Usage/],
  ] as const) {
    assert.equal(result.status, 2);
    assert.match(result.stderr, error);
    assert.equal(result.cargo, undefined);
  }
  const built = build(workspace);
  assert.equal(built.status, 0, built.stderr);
  assert.deepEqual(built.cargo, [
    join(import.meta.dirname, ".."),
    "build",
    "--locked",
    "--release",
    ...TARGET_FLAGS,
    ...SHIPPED_CARGO_PACKAGES.flatMap((name) => ["-p", name]),
  ]);
});

test("packaging commands compare --repo-root with its own snapshot", () => {
  const { work, snapshot, run: runScript } = inventoryLab();
  const root = ["--repo-root", work];
  const commands = [
    ["binary-inventory.ts", "build", ...TARGET_FLAGS, ...root],
    ["third-party-notices.ts", "check", ...TARGET_FLAGS, ...root],
    [
      "third-party-notices.ts",
      "generate",
      ...TARGET_FLAGS,
      "--out",
      join(work, "notices.md"),
      ...root,
    ],
  ] as const;
  const smoke = ["smoke", ...TARGET_FLAGS, "--version", "1.2.3", ...root];
  writeFileSync(snapshot, JSON.stringify(reviewed));
  for (const [script, ...args] of commands) {
    const { status, stderr, cargo } = runScript(extended, script, ...args);
    assert.equal(status, 2);
    assert.match(stderr, /is out of date/);
    assert.equal(cargo, undefined);
  }
  const stale = runScript(extended, "binary-inventory.ts", ...smoke);
  assert.match(stale.stderr, /is out of date/);

  writeFileSync(snapshot, "{}");
  const updated = runScript(extended, "binary-inventory.ts", "update", ...root);
  assert.equal(updated.status, 0, updated.stderr);
  assert.deepEqual(
    readBinaryInventory(work),
    deriveBinaryInventory({ packages: extended }),
  );
  for (const [script, ...args] of commands) {
    const { stderr, cargo } = runScript(extended, script, ...args);
    assert.doesNotMatch(stderr, /is out of date/);
    assert.equal(cargo?.[0], realpathSync(work));
    assert.ok(cargo.includes("new-tool-cli"));
  }
  const matching = runScript(extended, "binary-inventory.ts", ...smoke);
  assert.match(matching.stderr, /ENOENT/);
});

test("staging follows the snapshot of its repository root", async () => {
  const { work, snapshot } = inventoryLab();
  const options = {
    ...bundleOptions(work, "aarch64-apple-darwin"),
    repoRoot: work,
  };
  for (const [name, error] of [
    ["new-tool", /Missing required native binary: .*new-tool/],
    ["vps-observe", /Root helper listed as a native binary/],
  ] as const) {
    writeFileSync(
      snapshot,
      JSON.stringify({
        ...reviewed,
        nativeBinaries: [...NATIVE_BINARIES, name],
      }),
    );
    await assert.rejects(stageNativeBundle(options), error);
  }
});

const dispatchedRelease = () =>
  parseDocument(
    readFileSync(
      new URL("../.github/workflows/release.yml", import.meta.url),
      "utf8",
    ),
  );

test("a release starts only by hand and verifies its commit before it can sign", () => {
  const workflow = dispatchedRelease();
  const { on } = jsonRecord(workflow.toJS());
  assert.deepEqual(Object.keys(jsonRecord(on)), ["workflow_dispatch"]);
  const optional = { type: "boolean", required: false, default: false };
  assert.partialDeepStrictEqual(workflow.toJS(), {
    on: {
      workflow_dispatch: {
        inputs: {
          commit_sha: { type: "string", required: true },
          local_fallback: optional,
          allow_fallback_release: optional,
        },
      },
    },
    permissions: { contents: "read" },
    jobs: {
      release: {
        environment: "release",
        "runs-on": "ubuntu-24.04",
        concurrency: {
          group: "foreman-release-main",
          "cancel-in-progress": false,
        },
        permissions: { contents: "read", actions: "read" },
        steps: [
          {
            run: "node scripts/dispatch-release.ts --verify-server",
            env: {
              GH_TOKEN: "${{ github.token }}",
              COMMIT_SHA: "${{ inputs.commit_sha }}",
              GITHUB_SHA: "${{ github.sha }}",
              ALLOW_FALLBACK_RELEASE: "${{ inputs.allow_fallback_release }}",
            },
          },
          {
            id: "release",
            run: "node scripts/release.ts",
            env: { GH_TOKEN: "${{ steps.app-token.outputs.token }}" },
          },
        ],
        outputs: { tag: "${{ steps.release.outputs.tag }}" },
      },
    },
  });
  assert.deepEqual(stepNames(workflow, "release").slice(-3), [
    "Verify the commit passed main CI",
    "Configure release signing",
    "release",
  ]);
  const steps = workflow.getIn(["jobs", "release", "steps"]);
  assert.ok(isSeq(steps));
  for (const step of steps.items)
    assert.ok(isMap(step) && !step.has("if") && !step.has("continue-on-error"));
});

test("a release runs only for a dispatch on private main", () => {
  const workflow = dispatchedRelease();
  assert.ok(jobRuns(workflow, "release", { github: calledRun }));
  for (const change of [
    { event_name: "push" },
    { ref: "refs/heads/feature" },
    { repository: "vulcancodehq/foreman-public" },
  ])
    assert.equal(
      jobRuns(workflow, "release", { github: { ...calledRun, ...change } }),
      false,
    );
});

test("a dispatched release passes only the mirror credential to native publication", () => {
  const workflow = dispatchedRelease();
  assert.deepEqual(
    jsonRecord(
      jsonRecord(jsonRecord(workflow.toJS()).jobs)["release-binaries"],
    ),
    {
      needs: "release",
      if: "${{ !cancelled() && needs.release.result == 'success' && needs.release.outputs.tag != '' }}",
      uses: "./.github/workflows/release-binaries.yml",
      permissions: { contents: "write" },
      with: {
        tag: "${{ needs.release.outputs.tag }}",
        local_fallback: "${{ inputs.local_fallback == true }}",
      },
      secrets: { MIRROR_PUSH_TOKEN: "${{ secrets.MIRROR_PUSH_TOKEN }}" },
    },
  );
});

test("a dispatched release requests candidate verification after native publication", () => {
  assert.partialDeepStrictEqual(dispatchedRelease().toJS(), {
    jobs: {
      "dispatch-verification": {
        needs: ["release", "release-binaries"],
        if: "${{ !cancelled() && needs.release-binaries.result == 'success' && github.repository == 'vulcancodehq/foreman' && github.ref == 'refs/heads/main' && github.event_name == 'workflow_dispatch' && needs.release.outputs.tag != '' && needs.release-binaries.outputs.promotion_gate_bypassed != 'true' && needs.release-binaries.outputs.already_promoted != 'true' }}",
        environment: "release",
        "runs-on": "ubuntu-24.04",
        "timeout-minutes": 5,
        permissions: { contents: "read" },
        steps: [
          {
            uses: "actions/create-github-app-token@bcd2ba49218906704ab6c1aa796996da409d3eb1",
            id: "sandbox-token",
            with: {
              "client-id": "${{ vars.RELEASE_APP_CLIENT_ID }}",
              "private-key": "${{ secrets.RELEASE_APP_PRIVATE_KEY }}",
              repositories: "foreman-sandbox",
              "permission-contents": "write",
            },
          },
          {
            shell: "bash",
            env: {
              GH_TOKEN: "${{ steps.sandbox-token.outputs.token }}",
              TAG: "${{ needs.release.outputs.tag }}",
              REQUEST_ID: "${{ needs.release-binaries.outputs.request_id }}",
            },
          },
        ],
      },
    },
  });
  const script = workflowStep(
    "release.yml",
    "dispatch-verification",
    "Dispatch candidate verification",
  );
  for (const REQUEST_ID of ["", "00000000-0000-4000-8000-000000000001"])
    assert.deepEqual(stepArguments(script, { TAG: "v1.2.3", REQUEST_ID }), [
      "api",
      "repos/vulcancodehq/foreman-sandbox/dispatches",
      "-f",
      "event_type=verify-candidate",
      "-f",
      "client_payload[candidate_release]=v1.2.3",
      "-F",
      "client_payload[promote]=true",
      ...(REQUEST_ID ? ["-f", `client_payload[request_id]=${REQUEST_ID}`] : []),
    ]);
  for (const env of [
    { TAG: "main", REQUEST_ID: "" },
    { TAG: "v1.2.3", REQUEST_ID: "1" },
    { TAG: "v1.2.3", REQUEST_ID: "00000000-0000-1000-8000-000000000001" },
  ])
    assert.throws(() => stepArguments(script, env), /Invalid/);
});

test("bypassed releases dispatch a best-effort viewer sync", () => {
  const name = "Dispatch viewer sync";
  const script = workflowStep("release.yml", "sync-viewer", name);
  assert.equal(
    script,
    workflowStep("release-binaries.yml", "sync-viewer", name),
  );
  assert.deepEqual(stepArguments(script, {}), [
    "api",
    "repos/vulcancodehq/foreman-sandbox/dispatches",
    "-f",
    "event_type=sync-viewer",
  ]);
  for (const workflow of [dispatchedRelease(), releaseWorkflow()])
    assert.partialDeepStrictEqual(workflow.toJS(), {
      jobs: {
        "sync-viewer": {
          environment: "release",
          "runs-on": "ubuntu-24.04",
          "continue-on-error": true,
          permissions: { contents: "read" },
          steps: [
            {
              id: "sandbox-token",
              with: {
                repositories: "foreman-sandbox",
                "permission-contents": "write",
              },
            },
            {
              name,
              env: { GH_TOKEN: "${{ steps.sandbox-token.outputs.token }}" },
            },
          ],
        },
      },
    });
});

test("sync-viewer runs only when publish records viewer_sync_needed", () => {
  const needsOf = (
    o: Partial<{
      tag: string;
      result: JobResult;
      viewer_sync_needed: string;
    }> = {},
  ) => ({
    release: { result: "success", outputs: { tag: o.tag ?? "v1.2.3" } },
    "release-binaries": {
      result: o.result ?? "success",
      outputs: { viewer_sync_needed: o.viewer_sync_needed ?? "true" },
    },
    publish: {
      result: o.result ?? "success",
      outputs: { viewer_sync_needed: o.viewer_sync_needed ?? "true" },
    },
  });

  const baseRelease = { github: calledRun, needs: needsOf() };
  assert.ok(jobRuns(dispatchedRelease(), "sync-viewer", baseRelease));
  for (const override of [
    { github: { ...calledRun, event_name: "push" } },
    { github: { ...calledRun, ref: "refs/heads/x" } },
    { needs: needsOf({ tag: "" }) },
    { needs: needsOf({ result: "failure" }) },
    { needs: needsOf({ viewer_sync_needed: "false" }) },
  ])
    assert.equal(
      jobRuns(dispatchedRelease(), "sync-viewer", {
        ...baseRelease,
        ...override,
      }),
      false,
    );

  const baseBinaries = {
    github: standaloneRun,
    inputs: { reauthorize_only: false },
    needs: needsOf(),
  };
  assert.ok(jobRuns(releaseWorkflow(), "sync-viewer", baseBinaries));
  for (const override of [
    { github: calledRun },
    { github: { ...standaloneRun, ref: "refs/heads/x" } },
    { inputs: { reauthorize_only: true } },
    { needs: needsOf({ result: "failure" }) },
    { needs: needsOf({ viewer_sync_needed: "false" }) },
  ])
    assert.equal(
      jobRuns(releaseWorkflow(), "sync-viewer", {
        ...baseBinaries,
        ...override,
      }),
      false,
    );
});
