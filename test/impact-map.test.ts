import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { parse, stringify } from "yaml";
import { parseImpactMap } from "../scripts/impact-map.ts";
import {
  extractMemberPackageName,
  extractWorkspaceMembers,
} from "../scripts/packaging/cargo-version.ts";
import {
  buildReverseDeps,
  evaluateImpact,
  evaluateTrustedRange,
  gitRange,
  loadImpactMap,
  validateImpactMap,
  workspacePackages,
} from "../scripts/triage-impact.ts";

const root = join(import.meta.dirname, "..");
const suites = [
  "upgrade-doctor",
  "launch-stop-reclaim",
  "lifecycle-clean-and-arm",
  "webhook-races-and-conflicts",
  "visual-qa-and-pr-check",
  "restart-and-catchup",
] as const;
const [upgrade, , lifecycle, races, visual, restart] = suites;
const qaSuites = [upgrade, visual];
const cliSuites = suites.filter((suite) => suite !== races);
const rawMap = fs.readFileSync(
  join(root, "verification/impact-map.yaml"),
  "utf8",
);

function cargoShape(repo: string) {
  const packages = extractWorkspaceMembers(
    fs.readFileSync(join(repo, "Cargo.toml"), "utf8"),
  ).map((member) => {
    const manifest_path = join(repo, member, "Cargo.toml");
    const text = fs.readFileSync(manifest_path, "utf8");
    const name = extractMemberPackageName(text);
    const dependencies = text.split(/(?=^\[)/m).flatMap((section) => {
      const match = /(?:^\[|\.)(build-)?dependencies\]\n/.exec(section);
      if (!match) return [];
      const kind = match[1] ? "build" : null;

      return Array.from(
        section.matchAll(/^([\w-]+)(?:\.workspace)?\s*=/gm),
        ([, name]) => ({ name, kind }),
      );
    });

    return { id: name, name, manifest_path, dependencies };
  });

  return { packages, workspace_members: packages.map(({ id }) => id) };
}

const metadata = cargoShape(root);
const packages = workspacePackages(metadata);
const map = validateImpactMap(loadImpactMap(root), packages);

test("the live impact map is standard YAML and covers the canonical suites", () => {
  assert.deepEqual(loadImpactMap(), parse(rawMap));
  assert.deepEqual(map.suites, suites);
});

test("validation rejects incomplete, malformed or overlapping mappings", () => {
  const reject = (override: object, error: RegExp) =>
    assert.throws(
      () => validateImpactMap({ ...map, ...override }, packages),
      error,
    );

  const missing = { ...map.crates };
  delete missing.foremand;
  reject({ crates: missing }, /Missing workspace crate foremand/);
  reject(
    { crates: { ...map.crates, ghost: [] } },
    /Unknown workspace crate ghost/,
  );
  reject(
    { suites: [...suites, "unreachable-suite"] },
    /Missing suite unreachable-suite/,
  );
  reject({ suites: [...suites, upgrade] }, /unique kebab-case suite IDs/);
  reject({ ignores: [] }, /Unknown impact map key ignores/);
  for (const [prefix, suites, error] of [
    ["scripts/qa/", ["missing-suite"], /Unknown suite missing-suite/],
    ["scripts/qa", [upgrade], /must end with \//],
    ["scripts/qa/", [], /must select at least one suite/],
  ] as const)
    reject({ paths: [{ prefix, suites }] }, error);
  for (const [override, error] of [
    [{ prefix: [] }, /Unknown docs_only key prefix/],
    [{ prefixes: ["docs"] }, /must end with \//],
    [{ prefixes: ["crates/"] }, /overlaps runtime path crates\//],
    [
      { exact: ["scripts/release.ts"] },
      /overlaps runtime path scripts\/release\.ts/,
    ],
    [
      { prefixes: ["scripts/qa/notes/"] },
      /overlaps runtime path scripts\/qa\//,
    ],
  ] as const)
    reject({ docs_only: { ...map.docs_only, ...override } }, error);
  for (const path of ["../foo", "/foo", "C:/foo", "foo\\bar", "foo\0bar"])
    reject(
      { docs_only: { ...map.docs_only, exact: [path] } },
      /Invalid exact path/,
    );

  const atRoot = packages.map((pkg) =>
    pkg.name === "foremand"
      ? { ...pkg, manifest_path: join(root, "Cargo.toml") }
      : pkg,
  );
  assert.throws(
    () => validateImpactMap(map, atRoot),
    /must be in a subdirectory/,
  );
});

test("the manifest parser rejects unsupported YAML syntax", () => {
  for (const [source, error] of [
    ["suites:\n  -: upgrade-doctor\n", /Invalid impact map entry/],
    ["suites: [.5]\n", /Unsupported impact map scalar/],
    ["version: 1\nversion: 1\n", /Invalid impact map block/],
    ["version: 1\n  suites: []\n", /Invalid impact map indentation/],
    ["docs_only:\n\texact: []\n", /Tabs are unsupported/],
    ["version: 1 # inline\n", /Unsupported impact map scalar/],
  ] as const)
    assert.throws(() => parseImpactMap(source), error);
});

test("the floor classifies local and workspace paths", () => {
  for (const [path, expected] of Object.entries({
    "crates/foreman-qa/src/lib.rs": qaSuites,
    "crates/foreman-roles-helper/src/main.rs": [upgrade],
    "crates/foreman-rundir-helper/src/main.rs": [upgrade],
    "crates/foreman-protocol/src/lib.rs": suites,
    "scripts/launchd/foo.plist": [upgrade, visual, restart],
    "scripts/qa/capture-shim.mjs": [upgrade, visual],
    "packages/pair/skills/land/SKILL.md": [upgrade, lifecycle, races],
    "packages/pair/skills/review-rubric.md": [upgrade, lifecycle, races],
    "packages/workflow/skills/foo/SKILL.md": [upgrade],
    "scripts/packaging/native-release.ts": [upgrade],
    "packaging/notices/inventory.json": [upgrade],
    "scripts/mirror-ci.ts": [upgrade],
    "scripts/mirror-ci-download.ts": [upgrade],
    "scripts/mirror-ci-lib.ts": [upgrade],
    "scripts/mirror-ci-poll.ts": [upgrade],
    ".github/workflows/build-binaries.yml": [upgrade],
    ".github/workflows/promote-release.yml": [upgrade],
    "contract/schema/foreman-config.schema.json": suites,
    "crates/foreman-cli/src/logs.rs": cliSuites,
    "crates/foreman-cli/src/debug_bundle.rs": cliSuites,
    "crates/foreman-cli/src/telemetry.rs": cliSuites,
    "crates/foremand/src/rpc/observability.rs": suites,
    "crates/foreman-e2e/tests/foo.rs": [],
    "crates/foreman-bench/src/soak.rs": [],
    "crates/foreman-test-support/src/lib.rs": [],
    "docs/testing.md": [],
    "scripts/macos-e2e/run.ts": [],
    "scripts/macos-e2e/drivers/isolation-probes.ts": [],
    "README.md": [],
    "SECURITY.md": [],
    "pilot/example/foreman.yml": [],
    "AGENTS.md": [],
    "CHANGELOG.md": [],
    "changes/1-foo.md": [],
    "verification/tla/LaneLifecycle.tla": [],
    "packages/workflow/tests/foo.test.mjs": [],
    "contract/CONTRACT.md": [],
    "test/impact-map.test.ts": [],
  })) {
    const result = evaluateImpact(map, packages, { files: [path] });
    assert.deepEqual(result.floor_suites, expected, path);
    assert.equal(result.skip_e2e, !expected.length, path);
  }
  const unknown = [
    "Cargo.lock",
    "Cargo.toml",
    "crates/brand-new/src/lib.rs",
    "package.json",
    "scripts/unknown-runtime.ts",
    "verification/impact-map.yaml",
  ];
  const unmapped = evaluateImpact(map, packages, { files: unknown });
  assert.deepEqual(unmapped.floor_suites, suites);
  assert.deepEqual(unmapped.unmapped_files, unknown);
});

test("the reverse dependency graph includes build edges and excludes dev edges", () => {
  const fixture = {
    id: "fixture",
    name: "fixture",
    manifest_path: root,
    dependencies: [
      { name: "foreman-qa", kind: "dev" },
      { name: "foreman-e2e", kind: "build" },
    ],
  };
  const graph = buildReverseDeps([...packages, fixture]);
  assert.deepEqual(graph.get("foreman-qa"), new Set(["foreman-qad"]));
  assert.deepEqual(graph.get("foreman-e2e"), new Set(["fixture"]));
});

function cli(cwd: string, ...args: string[]) {
  return spawnSync(
    process.execPath,
    [join(root, "scripts/triage-impact.ts"), ...args, "--json"],
    { cwd, encoding: "utf8" },
  );
}

test("the CLI accepts metadata from another cwd and rejects invalid flags or modes", () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-impact-"));
  fs.writeFileSync(join(dir.path, "metadata.json"), JSON.stringify(metadata));

  const run = (...args: string[]) =>
    cli(dir.path, "--metadata", "metadata.json", ...args);

  const validation = run("--validate");
  assert.equal(validation.status, 0, validation.stderr);
  assert.deepEqual(JSON.parse(validation.stdout), { valid: true });
  const result = run(
    "--files",
    "README.md,docs/testing.md",
    "--file",
    "crates/foreman-qa/src/lib.rs",
  );
  assert.equal(result.status, 0, result.stderr);
  assert.partialDeepStrictEqual(JSON.parse(result.stdout) as unknown, {
    floor_suites: qaSuites,
  });
  for (const args of [
    ["--unknown"],
    ["--base", "HEAD"],
    ["--base", "HEAD", "--head", "HEAD", "--file", "README.md"],
    ["--base", "no-such-ref", "--head", "HEAD"],
  ]) {
    const invalid = run(...args);
    assert.equal(invalid.status, 2, args.join(" "));
    assert.ok(invalid.stderr);
  }
});

const releaseInputs = {
  "Cargo.toml":
    '[workspace]\nmembers = ["crates/foreman-qad"]\n\n[workspace.package]\nversion = "1.0.0"\n',
  "Cargo.lock":
    'version = 4\n\n[[package]]\nname = "foreman-qad"\nversion = "1.0.0"\ndependencies = ["registry-crate"]\n\n[[package]]\nname = "registry-crate"\nversion = "3.2.1"\nsource = "registry+https://example.test/registry"\n',
  "package.json":
    '{"version":"1.0.0","scripts":{"validate":"node validate.ts"}}\n',
};
const qadCargo = '[package]\nname = "foreman-qad"\nversion.workspace = true\n';

function releaseFixture(repo: string) {
  const git = (...args: string[]) =>
    execFileSync("git", args, { cwd: repo, encoding: "utf8" }).trim();

  const put = (path: string, text: string) => {
    fs.mkdirSync(dirname(join(repo, path)), { recursive: true });
    fs.writeFileSync(join(repo, path), text);
  };

  git("init", "--quiet");

  const commit = (stage?: () => void) => {
    git("add", ".");
    stage?.();
    git("commit", "-qm", "Impact fixture");

    return git("rev-parse", "HEAD");
  };

  put(
    "verification/impact-map.yaml",
    stringify({
      ...map,
      crates: { "foreman-qad": qaSuites },
      paths: [{ prefix: "platform/", suites }],
    }),
  );
  put("crates/foreman-qad/Cargo.toml", qadCargo);
  for (const [path, content] of Object.entries(releaseInputs))
    put(path, content);
  const metadataPath = ".git/metadata.json";
  const metadata = cargoShape(repo);
  const members = workspacePackages(metadata);
  const fixtureMap = validateImpactMap(loadImpactMap(repo), members, repo);
  put(metadataPath, JSON.stringify(metadata));
  const base = commit();
  for (const [path, content] of Object.entries(releaseInputs))
    put(path, content.replace("1.0.0", "1.0.1"));
  put("CHANGELOG.md", "# 1.0.1\n");

  const range = (before: string, head: string) =>
    evaluateImpact(fixtureMap, members, gitRange(repo, before, head));

  return { base, release: commit(), put, commit, metadataPath, range, git };
}

test("Git ranges exclude only proven release version changes from the floor", () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-impact-range-"));
  const repo = fs.realpathSync(dir.path);
  const { base, release, put, commit, metadataPath, range, git } =
    releaseFixture(repo);
  const ignored_release_metadata = Object.keys(releaseInputs).sort();

  put("crates/foreman-qad/src/service.rs", "pub fn example() {}\n");
  let head = commit();
  assert.partialDeepStrictEqual(range(base, head), {
    ignored_release_metadata,
    floor_suites: qaSuites,
  });

  for (const [path, content] of Object.entries({
    "Cargo.toml":
      releaseInputs["Cargo.toml"] + "\n[profile.dev]\nopt-level = 1\n",
    "Cargo.lock": releaseInputs["Cargo.lock"].replace('"3.2.1"', '"3.2.2"'),
    "package.json": releaseInputs["package.json"].replace(
      "validate.ts",
      "validate-alt.ts",
    ),
  })) {
    put(path, content.replace("1.0.0", "1.0.2"));
    const next = commit();
    assert.partialDeepStrictEqual(range(head, next), {
      floor_suites: suites,
      unmapped_files: [path],
    });
    head = next;
  }

  const manifest = git("show", `${head}:Cargo.toml`)
    .replace('["crates/foreman-qad"]', '["crates/foreman-qad", "crates/new"]')
    .replace("1.0.2", "1.0.3");
  put("Cargo.toml", manifest);
  const lock = git("show", `${head}:Cargo.lock`).replace("1.0.2", "1.0.3");
  put("Cargo.lock", lock);
  put("crates/new/Cargo.toml", qadCargo.replace("foreman-qad", "new"));
  put("verification/impact-map.yaml", "version: 0\n");
  assert.ok(range(head, commit()).unmapped_files.includes("Cargo.lock"));
  const args = ["--repo", repo, "--base", base, "--head", release];
  const released = cli(repo, ...args, "--metadata", metadataPath);
  assert.equal(released.status, 0, released.stderr);
  assert.partialDeepStrictEqual(JSON.parse(released.stdout) as unknown, {
    ignored_release_metadata,
    floor_suites: [],
    skip_e2e: true,
  });
  const live = cli(repo, ...args);
  assert.equal(live.status, 2);
  assert.match(live.stderr, /--head to match HEAD/);
});

test("a trusted map replaces the one in the evaluated commit", () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-impact-map-"));
  const repo = fs.realpathSync(dir.path);
  const { release: base, put, commit, metadataPath } = releaseFixture(repo);
  put("platform/service.ts", "export {};\n");
  const head = commit();
  const metadata = join(repo, metadataPath);
  const range = ["--repo", repo, "--base", base, "--head", head];

  const expectFloor = (floor_suites: readonly string[], ...args: string[]) => {
    const result = cli(repo, ...range, "--metadata", metadata, ...args);
    assert.equal(result.status, 0, result.stderr);
    assert.partialDeepStrictEqual(JSON.parse(result.stdout) as unknown, {
      floor_suites,
    });
  };

  expectFloor(suites);
  put(
    "verification/impact-map.yaml",
    stringify({
      ...map,
      crates: { "foreman-qad": suites },
      paths: [{ prefix: "platform/", suites: [upgrade] }],
    }),
  );
  expectFloor(suites);
  expectFloor([upgrade], "--map", join(repo, "verification/impact-map.yaml"));
  assert.partialDeepStrictEqual(
    evaluateTrustedRange(base, head, { repoRoot: repo, metadata }),
    { suites, floor_suites: [upgrade], unmapped_files: [] },
  );
});

test("Git ranges follow both rename paths and fail closed for non-regular entries", () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-impact-modes-"));
  const repo = fs.realpathSync(dir.path);
  const { release, put, commit, range, git } = releaseFixture(repo);
  const service = "crates/foreman-qad/src/service.rs";
  put(service, "pub fn example() {}\n");
  const serviceHead = commit();
  fs.mkdirSync(join(repo, "docs"));
  git("mv", service, "docs/moved.md");
  const renamed = commit();
  const rename = range(serviceHead, renamed);
  const renamedPaths = rename.files.map(({ path }) => path);
  assert.deepEqual(renamedPaths, [service, "docs/moved.md"]);
  assert.deepEqual(rename.floor_suites, qaSuites);

  put("package.json", releaseInputs["package.json"].replace("1.0.0", "1.0.2"));
  const executable = commit(() =>
    git("update-index", "--chmod=+x", "package.json"),
  );
  fs.unlinkSync(join(repo, "package.json"));
  const deleted = commit();
  fs.symlinkSync("moved.md", join(repo, "docs/link.md"));
  const gitlink = `160000,${release},docs/gitlink`;
  const links = commit(() =>
    git("update-index", "--add", "--cacheinfo", gitlink),
  );
  for (const [before, head, unmapped_files] of [
    [renamed, executable, ["package.json"]],
    [executable, deleted, ["package.json"]],
    [deleted, links, ["docs/gitlink", "docs/link.md"]],
  ] as const)
    assert.partialDeepStrictEqual(range(before, head), {
      floor_suites: suites,
      unmapped_files,
    });
});
