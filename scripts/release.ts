import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  appendFileSync,
  cpSync,
  existsSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { PAIR_HOSTS, pairAssets } from "./distribution/generate.ts";
import { isRecord, jsonRecord, readJsonRecord } from "./distribution/json.ts";
import {
  extractMemberPackageName,
  extractWorkspaceMembers,
  syncCargoWorkspaceVersion,
  updateCargoLockWorkspaceVersions,
  updateCargoTomlVersion,
} from "./packaging/cargo-version.ts";
import { RELEASE_TARGETS } from "./packaging/homebrew.ts";

export { syncCargoWorkspaceVersion };

export const ROOT = fileURLToPath(new URL("../", import.meta.url));
export const REPOSITORY = "vulcancodehq/foreman";
export const EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
export type Bump = "major" | "minor" | "patch";
export interface Plan {
  version: string;
  type: Bump | "initial";
  tag: string;
  notes: string;
  files: string[];
  sourceCommit: string;
}
export interface Command {
  (file: string, args: string[], cwd?: string): string;
}

export const run: Command = (file, args, cwd = ROOT) => {
  const result = spawnSync(file, args, {
    cwd,
    encoding: "utf8",
    timeout: 120_000,
  });
  if (result.error) throw result.error;
  if (result.status !== 0)
    throw new Error(
      `${file} ${args.join(" ")} failed (${result.status}): ${result.stderr.trim()}`,
    );

  return result.stdout;
};

const git = (cmd: Command, cwd: string, ...args: string[]) =>
  cmd("git", args, cwd).trim();

const jsonAt = (cmd: Command, cwd: string, ref: string) =>
  jsonRecord(JSON.parse(git(cmd, cwd, "show", `${ref}:package.json`)));

const versionAt = (cmd: Command, cwd: string, ref: string) =>
  String(jsonAt(cmd, cwd, ref).version);

const names = (text: string) => text.split("\0").filter(Boolean);

type RefRange = readonly [before: string, after: string];

const paths = (cmd: Command, cwd: string, [before, after]: RefRange) =>
  names(
    cmd(
      "git",
      ["diff", "--no-renames", "--name-only", "-z", before, after],
      cwd,
    ),
  );

const normalizedPackage = (value: Record<string, unknown>) => {
  const copy = structuredClone(value);
  delete copy.version;
  delete copy.devDependencies;
  delete copy.packageManager;
  const scripts = copy.scripts;
  const releaseScripts = new Set(["preinstall", "install", "postinstall"]);
  if (isRecord(scripts))
    copy.scripts = Object.fromEntries(
      Object.entries(scripts).filter(([name]) => releaseScripts.has(name)),
    );

  return copy;
};

const pairSourceFiles = pairAssets.files.map((file) => `packages/pair/${file}`);

const pairSourcePrefixes = pairAssets.directories.map(
  (directory) => `packages/pair/${directory}/`,
);

const pairHostPrefixes = PAIR_HOSTS.map(
  (host) => `packages/pair/hosts/${host.id}/`,
);

export function sourcePath(path: string): boolean {
  if (
    path.startsWith("crates/foreman-bench/") ||
    path.startsWith("crates/foreman-e2e/") ||
    path.startsWith("crates/foreman-test-support/")
  )
    return false;

  return (
    path === "package.json" ||
    [
      "Cargo.toml",
      "Cargo.lock",
      "rust-toolchain.toml",
      "contract/package.json",
      "packages/pair/package.json",
      "packages/workflow/package.json",
      ...pairSourceFiles,
    ].includes(path) ||
    [
      "crates/",
      "scripts/qa/",
      "scripts/launchd/",
      "packaging/homebrew/",
      "packaging/notices/",
      "scripts/packaging/",
      "scripts/distribution/",
      ...pairSourcePrefixes,
      ...pairHostPrefixes,
      "packages/workflow/skills/",
    ].some((prefix) => path.startsWith(prefix)) ||
    path === "contract/CONTRACT.md" ||
    path.startsWith("contract/schema/") ||
    path.startsWith("contract/examples/") ||
    path.startsWith("skills/")
  );
}

export function changedSource(
  cwd: string,
  before: string,
  after: string,
  cmd: Command = run,
): string[] {
  return paths(cmd, cwd, [before, after]).filter((path) => {
    if (!sourcePath(path)) return false;
    if (
      [
        "contract/package.json",
        "packages/pair/package.json",
        "packages/workflow/package.json",
      ].includes(path)
    ) {
      const fields = (ref: string) => {
        const value =
          ref === EMPTY_TREE || !git(cmd, cwd, "ls-tree", ref, "--", path)
            ? {}
            : jsonRecord(JSON.parse(git(cmd, cwd, "show", `${ref}:${path}`)));

        return [value.version, value.engines, value.interfaces];
      };

      return JSON.stringify(fields(before)) !== JSON.stringify(fields(after));
    }
    if (path !== "package.json") return true;
    const oldPkg = before === EMPTY_TREE ? {} : jsonAt(cmd, cwd, before);

    return (
      JSON.stringify(normalizedPackage(oldPkg)) !==
      JSON.stringify(normalizedPackage(jsonAt(cmd, cwd, after)))
    );
  });
}

export function bumpType(message: string): Bump {
  if (
    /^[a-z]+(?:\([^\n)]+\))?!:/i.test(message) ||
    /^BREAKING[ -]CHANGE:/m.test(message)
  )
    return "major";
  if (/^feat(?:\([^\n)]+\))?:/i.test(message)) return "minor";

  return "patch";
}

export function nextVersion(version: string, type: Bump): string {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  const [major, minor, patch] = version.split(".").map(Number);
  assert.ok(major !== undefined && minor !== undefined && patch !== undefined);
  if (type === "major")
    return major === 0 ? `0.${minor + 1}.0` : `${major + 1}.0.0`;
  if (type === "minor") return `${major}.${minor + 1}.0`;

  return `${major}.${minor}.${patch + 1}`;
}

export const escapeMarkdown = (value: string) =>
  value.replace(/[\\`*_<>[\]]/g, "\\$&").replaceAll("@", "&#64;");

function highest(values: Bump[]): Bump {
  if (values.includes("major")) return "major";

  return values.includes("minor") ? "minor" : "patch";
}

const releaseTags = (cwd: string, cmd: Command) => {
  const tags = git(cmd, cwd, "tag", "-l", "v*", "--sort=-v:refname")
    .split("\n")
    .filter(Boolean);
  assert.ok(
    tags.every((tag) => /^v\d+\.\d+\.\d+$/.test(tag)),
    "Unrecognized v* release tag",
  );

  return tags;
};

export function lastRelease(
  cwd: string,
  head = "HEAD",
  cmd: Command = run,
): string | null {
  const tags = releaseTags(cwd, cmd);
  if (!tags.length) return null;
  const version = versionAt(cmd, cwd, head);
  const expected = `v${version}`;
  assert.equal(
    tags[0],
    expected,
    `package version ${version} does not match highest release tag ${tags[0]}`,
  );
  assert.ok(
    tags.includes(expected),
    `package version ${version} has no release tag`,
  );

  return expected;
}

const commitsSince = (cwd: string, [before, head]: RefRange, cmd: Command) => {
  const range = before === EMPTY_TREE ? head : `${before}..${head}`;

  return git(cmd, cwd, "log", "--no-merges", "--format=%H", range)
    .split("\n")
    .filter(Boolean)
    .map((hash) => {
      const parent =
        git(cmd, cwd, "rev-list", "--parents", "-n", "1", hash).split(" ")[1] ??
        EMPTY_TREE;

      return {
        hash,
        message: git(cmd, cwd, "show", "-s", "--format=%B", hash),
        files: changedSource(cwd, parent, hash, cmd),
      };
    })
    .filter((commit) => commit.files.length > 0);
};

const fragments = (cwd: string, [before, head]: RefRange, cmd: Command) => {
  const added = names(
    cmd(
      "git",
      [
        "diff",
        "--no-renames",
        "--diff-filter=A",
        "--name-only",
        "-z",
        before,
        head,
        "--",
        "changes",
      ],
      cwd,
    ),
  )
    .filter((path) => /^changes\/\d+-.+\.md$/.test(path))
    .sort(
      (a, b) =>
        Number(a.match(/^changes\/(\d+)/)?.[1]) -
          Number(b.match(/^changes\/(\d+)/)?.[1]) || a.localeCompare(b),
    );

  return added
    .map((path) =>
      git(cmd, cwd, "show", `${head}:${path}`)
        .replace(/^#{1,6}(?=\s)/gm, (marks) =>
          "#".repeat(Math.min(6, marks.length + 2)),
        )
        .trim(),
    )
    .join("\n\n");
};

export function planRelease(
  cwd = ROOT,
  head = "HEAD",
  date = new Date().toISOString().slice(0, 10),
  cmd: Command = run,
): Plan | null {
  head = git(cmd, cwd, "rev-parse", head);
  const previous = lastRelease(cwd, head, cmd);
  const before = previous ?? EMPTY_TREE;
  if (previous) git(cmd, cwd, "merge-base", "--is-ancestor", previous, head);
  const files = changedSource(cwd, before, head, cmd);
  if (previous && !files.length) return null;
  const range = [before, head] as const;
  const commits = commitsSince(cwd, range, cmd);
  const type = previous
    ? highest(commits.map((commit) => bumpType(commit.message)))
    : "initial";
  const version =
    type === "initial"
      ? versionAt(cmd, cwd, head)
      : nextVersion(versionAt(cmd, cwd, before), type);
  const fallback = (
    commits.length
      ? commits
      : [
          {
            hash: head,
            message: git(cmd, cwd, "show", "-s", "--format=%B", head),
          },
        ]
  )
    .map(
      ({ hash, message }) =>
        `- ${escapeMarkdown(message.split("\n")[0] ?? "")} ([${hash.slice(0, 7)}](https://github.com/${REPOSITORY}/commit/${hash})).`,
    )
    .join("\n");
  const notes = `## ${version} — ${date}\n\n${fragments(cwd, range, cmd) || fallback}\n`;

  return {
    version,
    type,
    tag: `v${version}`,
    notes,
    files,
    sourceCommit: head,
  };
}

export function cleanHead(cwd: string, cmd: Command = run): string {
  assert.equal(
    git(cmd, cwd, "status", "--porcelain"),
    "",
    "Release checkout must be clean",
  );

  return git(cmd, cwd, "rev-parse", "HEAD");
}

function commitReleaseMetadata(
  cwd: string,
  plan: Plan,
  cmd: Command,
): string[] {
  if (plan.type !== "initial") {
    const pkg = readJsonRecord(join(cwd, "package.json"));
    pkg.version = plan.version;
    writeFileSync(
      join(cwd, "package.json"),
      `${JSON.stringify(pkg, null, 2)}\n`,
    );
  }
  const changelog = join(cwd, "CHANGELOG.md");
  const existing = existsSync(changelog)
    ? readFileSync(changelog, "utf8")
    : "# Changelog\n";
  assert.ok(existing.startsWith("# Changelog\n"));
  writeFileSync(
    changelog,
    `# Changelog\n\n${plan.notes}\n${existing.slice("# Changelog\n".length).trimStart()}`,
  );
  const expected =
    plan.type === "initial"
      ? ["CHANGELOG.md"]
      : ["CHANGELOG.md", "package.json"];
  if (existsSync(join(cwd, "Cargo.toml")))
    expected.push(...syncCargoWorkspaceVersion(cwd, plan.version));
  git(cmd, cwd, "add", "--", ...expected);
  assert.deepEqual(
    git(cmd, cwd, "diff", "--cached", "--name-only").split("\n").sort(),
    expected.sort(),
    "Release commit changed unexpected paths",
  );
  git(
    cmd,
    cwd,
    "commit",
    "-S",
    "-m",
    `chore(release): ${plan.version}`,
    "-m",
    "[skip ci]",
  );

  return expected;
}

export function commitRelease(
  cwd: string,
  plan: Plan,
  cmd: Command = run,
): string {
  assert.equal(
    cleanHead(cwd, cmd),
    plan.sourceCommit,
    "Release source changed after planning",
  );
  const expected = commitReleaseMetadata(cwd, plan, cmd);
  if (existsSync(join(cwd, "scripts/distribution/generate.ts"))) {
    const candidate = cleanHead(cwd, cmd);
    const temporary = mkdtempSync(join(tmpdir(), "foreman-release-preflight-"));
    try {
      cmd(
        "node",
        [
          "scripts/distribution/generate.ts",
          join(temporary, "distribution"),
          "--commit",
          candidate,
        ],
        cwd,
      );
    } catch (error) {
      assert.equal(
        cleanHead(cwd, cmd),
        candidate,
        "Release candidate changed during preflight; refusing cleanup",
      );
      git(cmd, cwd, "reset", "--soft", plan.sourceCommit);
      git(
        cmd,
        cwd,
        "restore",
        "--source",
        plan.sourceCommit,
        "--staged",
        "--worktree",
        "--",
        ...expected,
      );
      throw error;
    } finally {
      rmSync(temporary, { recursive: true, force: true });
    }
  }
  git(cmd, cwd, "tag", "-s", plan.tag, "-m", `Release ${plan.version}`);
  git(cmd, cwd, "verify-commit", "HEAD");
  git(cmd, cwd, "verify-tag", plan.tag);

  return cleanHead(cwd, cmd);
}

export function verifyVersionTag(
  cwd: string,
  tag: string,
  cmd: Command = run,
): string {
  assert.match(tag, /^v\d+\.\d+\.\d+$/);
  assert.equal(
    git(cmd, cwd, "cat-file", "-t", tag),
    "tag",
    "Release tag must be annotated",
  );
  git(cmd, cwd, "verify-tag", tag);
  git(cmd, cwd, "verify-commit", `${tag}^{commit}`);
  assert.equal(
    git(cmd, cwd, "log", "-1", "--format=%s", `${tag}^{commit}`),
    `chore(release): ${tag.slice(1)}`,
    "Release tag must point to a release commit",
  );
  assert.equal(
    git(cmd, cwd, "rev-list", "--parents", "-n", "1", tag).split(" ").length,
    2,
    "Release commit must have one parent",
  );
  const source = git(cmd, cwd, "rev-parse", `${tag}^`);
  assert.equal(versionAt(cmd, cwd, tag), tag.slice(1));
  const changed = paths(cmd, cwd, [source, tag]).sort();
  assert.ok(
    changed.every((path) =>
      ["package.json", "CHANGELOG.md", "Cargo.toml", "Cargo.lock"].includes(
        path,
      ),
    ),
    "Release commit changed source code",
  );
  assert.ok(changed.includes("CHANGELOG.md"), "Release commit lacks changelog");
  if (changed.includes("package.json")) {
    const before = jsonAt(cmd, cwd, source);
    const after = jsonAt(cmd, cwd, tag);
    delete before.version;
    delete after.version;
    assert.deepEqual(
      after,
      before,
      "Release changed package content beyond version",
    );
  }
  if (changed.includes("Cargo.toml") || changed.includes("Cargo.lock")) {
    verifyCargoReleaseDiff({ cwd, source, tag, cmd });
  }

  return source;
}

function verifyCargoReleaseDiff(params: {
  cwd: string;
  source: string;
  tag: string;
  cmd: Command;
}): void {
  const { cwd, source, tag, cmd } = params;
  const version = tag.slice(1);
  const beforeToml = cmd("git", ["show", `${source}:Cargo.toml`], cwd);
  const afterToml = cmd("git", ["show", `${tag}:Cargo.toml`], cwd);
  assert.equal(
    afterToml,
    updateCargoTomlVersion(beforeToml, version),
    "Release changed Cargo.toml beyond [workspace.package].version",
  );
  const memberNames = extractWorkspaceMembers(beforeToml).map((member) =>
    extractMemberPackageName(
      cmd("git", ["show", `${source}:${member}/Cargo.toml`], cwd),
    ),
  );
  const beforeLock = cmd("git", ["show", `${source}:Cargo.lock`], cwd);
  const afterLock = cmd("git", ["show", `${tag}:Cargo.lock`], cwd);
  assert.equal(
    afterLock,
    updateCargoLockWorkspaceVersions(beforeLock, memberNames, version),
    "Release changed Cargo.lock beyond local workspace member versions",
  );
}

interface ReleaseAsset {
  name: string;
  state: unknown;
  size: unknown;
}

interface Release {
  draft: boolean;
  assets: ReleaseAsset[];
}

function parseRelease(value: unknown): Release {
  const { draft, assets } = jsonRecord(value);
  assert.ok(
    typeof draft === "boolean" && Array.isArray(assets),
    "Invalid GitHub release",
  );

  return {
    draft,
    assets: assets.map((asset: unknown) => {
      const { name, state, size } = jsonRecord(asset);
      assert.ok(typeof name === "string", "Invalid GitHub release asset name");

      return { name, state, size };
    }),
  };
}

function isReadyAsset(asset: ReleaseAsset): boolean {
  return (
    asset.state === "uploaded" &&
    typeof asset.size === "number" &&
    asset.size > 0
  );
}

function findRelease(tag: string, cwd: string, cmd: Command): Release | null {
  let release: Release | null = null;
  // The tag lookup sees published releases only. Listing with the release App's
  // push access also sees drafts left by an interrupted publication.
  const projection = `{count: length, releases: [.[] | select(.tag_name == ${JSON.stringify(tag)}) | {tag_name, draft, assets: [.assets[] | {name, state, size}]}]}`;
  for (let page = 1; ; page++) {
    const { count, releases } = jsonRecord(
      JSON.parse(
        cmd(
          "gh",
          [
            "api",
            `repos/${REPOSITORY}/releases?per_page=100&page=${page}`,
            "--jq",
            projection,
          ],
          cwd,
        ),
      ),
    );
    assert.ok(
      typeof count === "number" && Array.isArray(releases),
      "Invalid GitHub release page",
    );
    const matches: unknown[] = releases;
    for (const match of matches) {
      assert.ok(!release, `Multiple GitHub releases use ${tag}`);
      release = parseRelease(match);
    }
    if (count < 100) return release;
  }
}

function hasReadyDistribution(
  release: Release,
  version: string,
  expected: string[],
): boolean {
  const native = new Set(["SHA256SUMS", "foreman.rb"]);
  for (const target of RELEASE_TARGETS) {
    const archive = `foreman-${version}-${target}.tar.gz`;
    native.add(archive);
    native.add(`${archive}.sha256`);
  }

  const distribution = release.assets.filter(({ name }) => !native.has(name));

  return (
    distribution.every(isReadyAsset) &&
    isDeepStrictEqual(distribution.map(({ name }) => name).sort(), expected)
  );
}

function buildDistributionAssets(
  {
    temp,
    source,
    tag,
    distributionName,
  }: {
    temp: string;
    source: string;
    tag: string;
    distributionName: string;
  },
  cmd: Command,
): string[] {
  const destination = join(temp, distributionName);
  cmd(
    "node",
    [
      "--input-type=module",
      "-e",
      `const {generateDistribution} = await import('./scripts/distribution/generate.ts'); generateDistribution(${JSON.stringify({ source, destination, commit: tag })});`,
    ],
    source,
  );
  const archive = join(temp, `${distributionName}.tar.gz`);
  cmd("tar", ["-czf", archive, "-C", temp, distributionName], source);
  const archiveChecksum = `${archive}.sha256`;
  writeFileSync(
    archiveChecksum,
    `${createHash("sha256").update(readFileSync(archive)).digest("hex")}  ${basename(archive)}\n`,
  );
  const receipt = join(temp, "release.json");
  cpSync(join(destination, "release.json"), receipt);

  return [archive, archiveChecksum, receipt];
}

function taggedChangelogSection(source: string, version: string): string {
  const changelog = readFileSync(join(source, "CHANGELOG.md"), "utf8");
  const section = changelog.match(
    new RegExp(
      `^## ${version.replaceAll(".", "\\.")} — [^\\n]+\\n[\\s\\S]*?(?=^## |$(?![\\s\\S]))`,
      "m",
    ),
  )?.[0];
  assert.ok(section, "Tagged changelog lacks release notes");

  return section;
}

/** Prepare distribution assets and return the tag awaiting native publication. */
export function publish(
  tag: string,
  cwd = ROOT,
  cmd: Command = run,
): string | null {
  verifyVersionTag(cwd, tag, cmd);
  const version = tag.slice(1);
  const release = findRelease(tag, cwd, cmd);
  if (release && !release.draft) return null;
  const distributionName = `foreman-distribution-${version}`;
  const archive = `${distributionName}.tar.gz`;
  const expected = [archive, `${archive}.sha256`, "release.json"];
  const temp = mkdtempSync(join(tmpdir(), "foreman-publish-"));
  const source = join(temp, "source");
  try {
    git(cmd, cwd, "worktree", "add", "--detach", source, tag);
    const notes = join(temp, "notes.md");
    writeFileSync(notes, taggedChangelogSection(source, version));
    if (!release)
      cmd(
        "gh",
        [
          "release",
          "create",
          tag,
          "--repo",
          REPOSITORY,
          "--verify-tag",
          "--draft",
          "--title",
          tag,
          "--notes-file",
          notes,
        ],
        source,
      );
    const assets = buildDistributionAssets(
      { temp, source, tag, distributionName },
      cmd,
    );
    cmd(
      "gh",
      ["release", "upload", tag, ...assets, "--repo", REPOSITORY, "--clobber"],
      source,
    );
    const refreshed = findRelease(tag, source, cmd);
    assert.ok(refreshed, "Expected exactly one release draft");
    assert.equal(refreshed.draft, true, "Published release is immutable");
    assert.ok(
      hasReadyDistribution(refreshed, version, expected),
      "Draft asset inventory differs from expected release assets or contains incomplete uploads",
    );

    return tag;
  } finally {
    if (existsSync(source))
      git(cmd, cwd, "worktree", "remove", "--force", source);
    rmSync(temp, { recursive: true, force: true });
  }
}

export async function releaseMain(
  cwd: string,
  expected: string,
  publisher: (tag: string) => string | null | Promise<string | null> = (tag) =>
    publish(tag, cwd),
  cmd: Command = run,
  githubOutput?: string,
): Promise<string> {
  const emitDraft = (tag: string | null) => {
    if (tag && githubOutput) appendFileSync(githubOutput, `tag=${tag}\n`);
  };

  assert.equal(
    cleanHead(cwd, cmd),
    expected,
    "Only the checked CI commit may release",
  );
  git(cmd, cwd, "fetch", "origin", "main", "--tags");
  const remote = git(cmd, cwd, "rev-parse", "origin/main");
  if (remote !== expected) {
    const tag = `v${versionAt(cmd, cwd, remote)}`;
    if (
      releaseTags(cwd, cmd).includes(tag) &&
      git(cmd, cwd, "rev-parse", `${tag}^{commit}`) === remote &&
      verifyVersionTag(cwd, tag, cmd) === expected
    ) {
      emitDraft(await publisher(tag));

      return `Recovered ${tag} from already-pushed source commit`;
    }

    return "Skipped stale CI commit";
  }
  const previous = lastRelease(cwd, expected, cmd);
  const previousDraft = previous ? await publisher(previous) : null;
  const plan = planRelease(cwd, expected, undefined, cmd);
  if (!plan) {
    emitDraft(previousDraft);

    return previousDraft
      ? `Recovered draft ${previousDraft}`
      : "No unreleased source changes";
  }
  commitRelease(cwd, plan, cmd);
  git(
    cmd,
    cwd,
    "push",
    "--atomic",
    "origin",
    "HEAD:refs/heads/main",
    `refs/tags/${plan.tag}`,
  );
  emitDraft(await publisher(plan.tag));

  return `Released Git tag ${plan.tag} from ${expected}`;
}

if (import.meta.main) {
  try {
    if (process.argv.length === 3 && process.argv[2] === "--preview")
      console.log(JSON.stringify(planRelease(), null, 2));
    else {
      assert.equal(
        process.argv.length,
        2,
        "Use --preview locally; publication is restricted to main CI",
      );
      assert.equal(process.env.GITHUB_ACTIONS, "true");
      assert.equal(process.env.GITHUB_REPOSITORY, REPOSITORY);
      assert.equal(process.env.GITHUB_REF, "refs/heads/main");
      assert.ok(
        ["push", "workflow_dispatch"].includes(
          process.env.GITHUB_EVENT_NAME ?? "",
        ),
      );
      const head = process.env.GITHUB_SHA;
      assert.ok(head);
      assert.match(head, /^[a-f0-9]{40}$/);
      assert.equal(
        jsonRecord(JSON.parse(run("gh", ["api", `repos/${REPOSITORY}`])))
          .private,
        true,
      );
      assert.ok(process.env.GITHUB_OUTPUT);
      console.log(
        await releaseMain(
          ROOT,
          head,
          undefined,
          run,
          process.env.GITHUB_OUTPUT,
        ),
      );
    }
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
