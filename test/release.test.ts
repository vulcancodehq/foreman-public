import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  cpSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { isMap, isSeq, parseDocument } from "yaml";
import { jsonRecord, readJsonRecord } from "../scripts/distribution/json.ts";
import {
  extractWorkspaceMembers,
  syncCargoWorkspaceVersion,
} from "../scripts/packaging/cargo-version.ts";
import { RELEASE_TARGETS } from "../scripts/packaging/homebrew.ts";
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

function exec(cwd: string, file: string, ...args: string[]): string {
  const result = spawnSync(file, args, { cwd, encoding: "utf8" });
  assert.equal(result.status, 0, `${file} ${args.join(" ")}: ${result.stderr}`);

  return result.stdout.trim();
}

interface Fixture {
  directory: string;
  source: string;
  origin: string;
  cleanup(): void;
  git(...args: string[]): string;
  change(path: string, text: string, message: string): string;
}

function fixture(): Fixture {
  const directory = mkdtempSync(join(tmpdir(), "foreman-release-test-"));
  const source = join(directory, "source");
  const origin = join(directory, "origin.git");
  mkdirSync(source);
  exec(directory, "git", "init", "--bare", origin);
  exec(source, "git", "init", "-b", "main");

  const git = (...args: string[]) => exec(source, "git", ...args);

  git("remote", "add", "origin", origin);
  git("config", "user.name", "Release Test");
  git("config", "user.email", "release@example.test");
  git("config", "commit.gpgsign", "false");
  const key = join(directory, "signing-key");
  exec(
    directory,
    "ssh-keygen",
    "-q",
    "-t",
    "ed25519",
    "-N",
    "",
    "-C",
    "release-test",
    "-f",
    key,
  );
  writeFileSync(
    join(directory, "allowed-signers"),
    `release@example.test ${readFileSync(`${key}.pub`, "utf8")}`,
  );
  git("config", "gpg.format", "ssh");
  git("config", "user.signingkey", key);
  git(
    "config",
    "gpg.ssh.allowedSignersFile",
    join(directory, "allowed-signers"),
  );

  const change = (path: string, text: string, message: string) => {
    mkdirSync(join(source, path, ".."), { recursive: true });
    writeFileSync(join(source, path), text);
    git("add", "--", path);
    git("-c", "commit.gpgsign=false", "commit", "-m", message);

    return git("rev-parse", "HEAD");
  };

  writeFileSync(
    join(source, "package.json"),
    '{"name":"@vulcancodehq/foreman","version":"0.1.0","private":true,"scripts":{}}\n',
  );
  mkdirSync(join(source, "crates/foreman-cli/src"), { recursive: true });
  writeFileSync(join(source, "crates/foreman-cli/src/main.rs"), "first\n");
  writeFileSync(join(source, ".gitignore"), "node_modules/\ntarget/\n");
  mkdirSync(join(source, "changes"));
  writeFileSync(
    join(source, "changes/100-package.md"),
    "# feat(package): package foreman\n\n## What changed\nA package.\n",
  );
  git("add", ".");
  git(
    "-c",
    "commit.gpgsign=false",
    "commit",
    "-m",
    "feat(package): initial package",
  );
  git("push", "-u", "origin", "main");

  return {
    directory,
    source,
    origin,
    git,
    change,
    cleanup: () => rmSync(directory, { recursive: true, force: true }),
  };
}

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

function parseDestinationOption(script: string): string {
  const raw = /generateDistribution\((.+)\);$/.exec(script)?.[1];
  assert.ok(raw, "expected generateDistribution call");
  const parsed: unknown = JSON.parse(raw);
  if (
    typeof parsed !== "object" ||
    parsed === null ||
    !("destination" in parsed) ||
    typeof parsed.destination !== "string"
  )
    throw new Error("expected destination string");

  return parsed.destination;
}

function uploaded(name: string) {
  return { name, state: "uploaded", size: 1 };
}

const incompleteUploads = [
  { state: "starter", size: 0 },
  { state: "starter", size: 1 },
  { state: "uploaded", size: 0 },
];

test("publisher leaves a verified draft, recovers partial native uploads and skips published releases", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const calls: string[] = [];
    let state: {
      draft: boolean;
      assets: ReturnType<typeof uploaded>[];
    } | null = null;
    let interrupted = false;

    const command: Command = (file, args, cwd = f.source) => {
      if (file === "node" && args[0] === "--input-type=module") {
        calls.push("generateDistribution");
        const destination = parseDestinationOption(args[2] ?? "");
        mkdirSync(destination);
        writeFileSync(join(destination, "release.json"), "{}\n");

        return "";
      }
      if (file === "tar" && args[0] === "-czf") {
        const archive = args[1];
        assert.ok(archive);
        writeFileSync(archive, "synthetic distribution");

        return "";
      }
      if (file === "gh") {
        calls.push(
          `gh ${args[0]}${args[0] === "release" ? ` ${args[1]}` : ""}`,
        );
        if (args[0] === "api")
          return JSON.stringify({
            count: state ? 1 : 0,
            releases: state
              ? [
                  {
                    tag_name: "v0.1.0",
                    draft: state.draft,
                    assets: state.assets,
                  },
                ]
              : [],
          });
        if (args[0] === "release" && args[1] === "create") {
          assert.ok(args.includes("--draft"));
          state = { draft: true, assets: [] };
        }
        if (args[0] === "release" && args[1] === "upload" && state) {
          assert.ok(args.includes("--clobber"));
          const assets = new Map(
            state.assets.map((asset) => [asset.name, asset]),
          );
          for (const path of args.slice(3, args.indexOf("--repo"))) {
            const name = path.split("/").at(-1) ?? path;
            assets.set(
              name,
              interrupted && name.endsWith(".tar.gz")
                ? { name, state: "starter", size: 0 }
                : uploaded(name),
            );
          }
          state.assets = [...assets.values()];
        }
        if (args[0] === "release" && args[1] === "edit" && state)
          state.draft = false;

        return "";
      }

      return exec(cwd, file, ...args);
    };

    const prepare = (tag: string) => publish(tag, f.source, command);

    const draft = prepare("v0.1.0");
    assert.ok(!calls.includes("gh release edit"));
    assert.equal(draft, "v0.1.0");
    const archive = "foreman-distribution-0.1.0.tar.gz";
    const distribution = [archive, `${archive}.sha256`, "release.json"].map(
      uploaded,
    );
    assert.deepEqual(state, { draft: true, assets: distribution });

    const priorAttemptUploadedAsset = { state: "uploaded", size: 2 };
    for (const fault of [priorAttemptUploadedAsset, ...incompleteUploads]) {
      state = {
        draft: true,
        assets: distribution.map((asset) =>
          asset.name === archive
            ? { ...asset, ...fault }
            : { ...asset, ...priorAttemptUploadedAsset },
        ),
      };
      calls.length = 0;
      prepare("v0.1.0");
      assert.deepEqual(state.assets, distribution);
      assert.ok(calls.includes("generateDistribution"));
      assert.ok(calls.includes("gh release upload"));
    }
    state = { draft: true, assets: [] };
    interrupted = true;
    assert.throws(() => prepare("v0.1.0"), /Draft asset inventory differs/);
    interrupted = false;

    const native = uploaded("foreman-0.1.0-aarch64-apple-darwin.tar.gz");
    state = { draft: true, assets: [native] };
    const output = join(f.directory, "output");
    const head = f.git("rev-parse", "HEAD");
    await releaseMain(f.source, head, prepare, run, output);
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
    assert.equal(state.draft, true);
    assert.deepEqual(state.assets, [native, ...distribution]);

    state.draft = false;
    calls.length = 0;
    await releaseMain(f.source, head, prepare, run, output);
    assert.deepEqual(calls, ["gh api"]);
    assert.equal(readFileSync(output, "utf8"), "tag=v0.1.0\n");
  } finally {
    f.cleanup();
  }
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

test("initial lookup when release history exceeds 1 MiB", async () => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const history = join(f.directory, "history.json");
    const pages = [
      Array.from({ length: 100 }, (_, index) => ({
        tag_name: `v9.0.${index}`,
        draft: false,
        body: "x".repeat(12_000),
        assets: [],
      })),
      [{ tag_name: "v0.1.0", draft: false, assets: [] }],
    ];
    writeFileSync(history, JSON.stringify(pages));
    assert.ok(readFileSync(history).length > 1024 * 1024);
    const requested: number[] = [];

    const command: Command = (file, args, cwd = f.source) => {
      if (file === "gh" && args[0] === "api") {
        const endpoint = args.find((arg) => arg.startsWith("repos/"));
        assert.ok(endpoint);
        const page = Number(
          new URL(endpoint, "https://example.test").searchParams.get("page") ??
            1,
        );
        requested.push(page);
        const filter = args[args.indexOf("--jq") + 1];
        if (args.includes("--jq"))
          assert.equal(
            filter,
            '{count: length, releases: [.[] | select(.tag_name == "v0.1.0") | {tag_name, draft, assets: [.assets[] | {name, state, size}]}]}',
          );

        return run(
          process.execPath,
          [
            "--input-type=module",
            "-e",
            `
          import { readFileSync } from 'node:fs';
          const pages = JSON.parse(readFileSync(process.argv[1], 'utf8'));
          const page = pages[Number(process.argv[2]) - 1] ?? [];
          process.stdout.write(JSON.stringify(process.argv[3] === 'true'
            ? {count: page.length, releases: page.filter(r => r.tag_name === 'v0.1.0').map(({tag_name, draft, assets}) => ({tag_name, draft, assets}))}
            : pages));
        `,
            history,
            String(page),
            String(args.includes("--jq")),
          ],
          cwd,
        );
      }
      assert.notEqual(file, "gh", "completed publication must stay immutable");

      return run(file, args, cwd);
    };

    publish("v0.1.0", f.source, command);
    assert.deepEqual(requested, [1, 2]);
  } finally {
    f.cleanup();
  }
});

test("release lookup consumes unfiltered pages and refuses duplicate tags and failed reads", async (t) => {
  const f = fixture();
  try {
    await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
    const match = { tag_name: "v0.1.0", draft: false, assets: [] };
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
              '{count: length, releases: [.[] | select(.tag_name == "v0.1.0") | {tag_name, draft, assets: [.assets[] | {name, state, size}]}]}',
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
            () => publish("v0.1.0", f.source, command),
            scenario.error,
          );
        else publish("v0.1.0", f.source, command);
        assert.deepEqual(requested, scenario.expected);
      });
  } finally {
    f.cleanup();
  }
});

interface PublicationCase {
  assets: ReturnType<typeof uploaded>[];
  isDraft: boolean;
  ready: boolean;
  promotionGate?: string;
  fault?:
    | "mismatch"
    | "no-archive"
    | "no-checksum"
    | "link-archive"
    | "link-checksum";
}

function runPublication(
  script: string,
  { assets, isDraft, fault, promotionGate }: PublicationCase,
) {
  const fake = `
    mktemp() {
      command mktemp "$@" "$TMPDIR/publication.XXXXXX"
    }
    gh() {
      echo "$*" >&2
      case "$1 $2" in
        "release view")
          while [[ $# -gt 0 && "$1" != "--jq" ]]; do shift; done
          jq -r "$2" <<< "$RELEASE" ;;
        "release download")
          while [[ $# -gt 0 && "$1" != "--dir" ]]; do shift; done
          local archive="foreman-distribution-1.2.3.tar.gz"
          [[ "$*" == *"--pattern $archive --pattern $archive.sha256" ]] || exit 2
          (
            cd "$2"
            printf distribution > "$archive"
            sha256sum "$archive" > "$archive.sha256"
            case "$FAULT" in
              mismatch) printf stale > "$archive" ;;
              no-archive) rm "$archive" ;;
              no-checksum) rm "$archive.sha256" ;;
              link-archive) mv "$archive" data && ln -s data "$archive" ;;
              link-checksum) mv "$archive.sha256" digest && ln -s digest "$archive.sha256" ;;
            esac
          ) ;;
        "release upload"|"release edit") ;;
        *) exit 2 ;;
      esac
    }
  `;
  const lab = mkdtempSync(join(tmpdir(), "foreman-native-publication-"));
  const output = join(lab, "github-output");
  try {
    writeFileSync(output, "");
    const result = spawnSync("/bin/bash", ["-c", fake + script], {
      cwd: lab,
      encoding: "utf8",
      env: {
        PATH: process.env.PATH,
        TAG: "v1.2.3",
        VERSION: "1.2.3",
        GITHUB_REPOSITORY: "test/repo",
        GITHUB_OUTPUT: output,
        RELEASE_PROMOTION_GATE: promotionGate,
        RELEASE: JSON.stringify({ isDraft, assets }),
        FAULT: fault ?? "",
        TMPDIR: lab,
      },
    });
    const commands = result.stderr.match(/^release .+$/gm) ?? [];

    return { commands, result, output: readFileSync(output, "utf8") };
  } finally {
    rmSync(lab, { recursive: true, force: true });
  }
}

function publicationCases(native: string[]): PublicationCase[] {
  const required = [
    ...native,
    "foreman-distribution-1.2.3.tar.gz",
    "foreman-distribution-1.2.3.tar.gz.sha256",
    "release.json",
  ];
  const complete = required.map(uploaded);

  return [
    { assets: complete, isDraft: true, ready: true, promotionGate: "false" },
    { assets: complete, isDraft: true, ready: true },
    ...["", "true", "anything-else", "FALSE"].map((promotionGate) => ({
      assets: complete,
      isDraft: true,
      ready: true,
      promotionGate,
    })),
    { assets: complete, isDraft: false, ready: true },
    { assets: complete, isDraft: false, ready: true, promotionGate: "false" },
    { assets: complete, isDraft: true, ready: false, fault: "mismatch" },
    {
      assets: complete,
      isDraft: true,
      ready: false,
      fault: "mismatch",
      promotionGate: "false",
    },
    { assets: complete, isDraft: true, ready: false, fault: "no-archive" },
    { assets: complete, isDraft: true, ready: false, fault: "no-checksum" },
    { assets: complete, isDraft: true, ready: false, fault: "link-archive" },
    { assets: complete, isDraft: true, ready: false, fault: "link-checksum" },
    ...required.map((missing) => ({
      assets: complete.filter(({ name }) => name !== missing),
      isDraft: true,
      ready: false,
    })),
    ...incompleteUploads.map((fault) => ({
      assets: complete.map((asset) =>
        asset.name === "foreman-distribution-1.2.3.tar.gz"
          ? { ...asset, ...fault }
          : asset,
      ),
      isDraft: true,
      ready: false,
    })),
  ];
}

test("native publication verifies every required asset before applying the promotion gate", () => {
  const file = new URL(
    "../.github/workflows/release-binaries.yml",
    import.meta.url,
  );
  const workflow = parseDocument(readFileSync(file, "utf8"));
  const steps = workflow.getIn(["jobs", "publish", "steps"]);
  assert.ok(isSeq(steps));
  const script = steps.getIn([steps.items.length - 1, "run"]);
  assert.ok(typeof script === "string");
  const native = RELEASE_TARGETS.flatMap((target) => {
    const tar = `foreman-1.2.3-${target}.tar.gz`;

    return [tar, `${tar}.sha256`];
  });
  native.push("SHA256SUMS", "foreman.rb");
  for (const scenario of publicationCases(native)) {
    const { ready, isDraft, fault, promotionGate } = scenario;
    const { commands, result, output } = runPublication(script, scenario);
    const bypassed = promotionGate === "false";
    const flags = bypassed ? "--latest" : "--prerelease --latest=false";
    const [view, upload, inventory, download] = commands;
    assert.ok(view && inventory, result.stderr);
    assert.match(view, /^release view v1\.2\.3 /);
    assert.equal(
      upload,
      `release upload v1.2.3 ${native.map((name) => `dist-native/${name}`).join(" ")} --repo test/repo --clobber`,
      result.stderr,
    );
    assert.match(inventory, /^release view v1\.2\.3 .*--json assets/);
    assert.deepEqual(
      commands.filter((line) => line.startsWith("release edit")),
      ready && isDraft
        ? [`release edit v1.2.3 --repo test/repo --draft=false ${flags}`]
        : [],
      JSON.stringify(scenario),
    );
    assert.equal(result.status === 0, ready, result.stderr);
    assert.equal(output, ready ? `promotion_gate_bypassed=${bypassed}\n` : "");
    if (fault || ready) {
      assert.ok(download, result.stderr);
      assert.match(download, /^release download v1\.2\.3 /);
    } else assert.equal(commands.length, 3);
  }
  assert.equal(steps.getIn([steps.items.length - 1, "id"]), "publish");
  assert.equal(
    workflow.getIn(["jobs", "publish", "outputs", "promotion_gate_bypassed"]),
    "${{ steps.publish.outputs.promotion_gate_bypassed }}",
  );
  assert.equal(
    workflow.getIn([
      "on",
      "workflow_call",
      "outputs",
      "promotion_gate_bypassed",
      "value",
    ]),
    "${{ jobs.publish.outputs.promotion_gate_bypassed }}",
  );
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
    assert.equal(members.length, 23);
    assert.ok(members.includes("crates/foreman-host-config"));
    assert.ok(members.includes("crates/foreman-harness"));
    assert.ok(members.includes("crates/foreman-roles-helper"));
    assert.ok(members.includes("crates/foreman-rundir-helper"));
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

function mainCiWorkflow() {
  return parseDocument(
    readFileSync(
      new URL("../.github/workflows/ci.yml", import.meta.url),
      "utf8",
    ),
  );
}

test("main CI gates release and passes only the mirror credential to native publication", () => {
  const ci = mainCiWorkflow();
  const needs = ci.getIn(["jobs", "check", "needs"]);
  assert.ok(isSeq(needs));
  const gates = [
    "mirror-ci",
    "changes",
    "repo-checks",
    "workflow",
    "rust",
    "rust-linux",
  ];
  assert.deepEqual(needs.items.map(String), [...gates, "formal"]);
  assert.partialDeepStrictEqual(ci.toJS(), {
    jobs: {
      release: {
        concurrency: {
          group: "foreman-release-main",
          "cancel-in-progress": false,
        },
        steps: [{ id: "release", run: "node scripts/release.ts" }],
        outputs: { tag: "${{ steps.release.outputs.tag }}" },
      },
      "release-binaries": {
        needs: "release",
        if: "${{ !cancelled() && needs.release.result == 'success' && needs.release.outputs.tag != '' }}",
        uses: "./.github/workflows/release-binaries.yml",
        permissions: { contents: "write" },
        with: {
          tag: "${{ needs.release.outputs.tag }}",
          local_fallback: "${{ inputs.local_fallback == true }}",
        },
      },
    },
  });
  const secrets = ci.getIn(["jobs", "release-binaries", "secrets"]);
  assert.ok(isMap(secrets));
  assert.deepEqual(secrets.toJSON(), {
    MIRROR_PUSH_TOKEN: "${{ secrets.MIRROR_PUSH_TOKEN }}",
  });
});

test("main CI dispatches candidate verification after native publication", () => {
  const ci = mainCiWorkflow();
  assert.partialDeepStrictEqual(ci.toJS(), {
    jobs: {
      "dispatch-verification": {
        needs: ["release", "release-binaries"],
        if: "${{ !cancelled() && needs.release-binaries.result == 'success' && github.repository == 'vulcancodehq/foreman' && github.ref == 'refs/heads/main' && (github.event_name == 'push' || github.event_name == 'workflow_dispatch') && needs.release.outputs.tag != '' && needs.release-binaries.outputs.promotion_gate_bypassed != 'true' }}",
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
            },
          },
        ],
      },
    },
  });
  const run = ci.getIn(["jobs", "dispatch-verification", "steps", 1, "run"]);
  assert.ok(typeof run === "string");
  assert.ok(run.startsWith("set -euo pipefail\n"));
  const tagPattern = String.raw`^v[0-9]+\.[0-9]+\.[0-9]+$`;
  assert.ok(run.includes(`if [[ ! "$TAG" =~ ${tagPattern} ]]; then`));
  const dispatch = "repos/vulcancodehq/foreman-sandbox/dispatches";
  assert.ok(run.includes(`exit 1\nfi\ngh api ${dispatch}`));
  assert.match(run, /-f event_type=verify-candidate\b/);
  assert.ok(run.includes('-f "client_payload[candidate_release]=$TAG"'));
  assert.ok(run.includes('-F "client_payload[promote]=true"'));
});
