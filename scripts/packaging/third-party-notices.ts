import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { jsonRecord } from "../distribution/json.ts";
import {
  currentBinaryInventory,
  updateBinaryInventory,
} from "./binary-inventory.ts";
import {
  assertLicensed,
  readCrateNotices,
  type ShippedPackage,
} from "./crate-licenses.ts";
import {
  RELEASE_TARGETS,
  assertReleaseTarget,
  type ReleaseTarget,
} from "./homebrew.ts";
import { list, optionalText, rows, text } from "./json-fields.ts";
import {
  SHIPPED_CARGO_PACKAGES,
  renderNoticesDocument,
  validateThirdPartyNotices,
  type NoticeEntry,
} from "./notices-document.ts";
import {
  assertInventory,
  formatInventory,
  inventoryPath,
  lockedChecksums,
  readDependencyPins,
  type TargetInventory,
} from "./notices-inventory.ts";
import {
  decodeUtf8,
  loadReviewedNotices,
  readContained,
  sha256,
  type ReviewedNotices,
} from "./reviewed-notices.ts";

export { SHIPPED_CARGO_PACKAGES, validateThirdPartyNotices };

export interface NoticesInput {
  target: ReleaseTarget;
  /** Output of `cargo tree --prefix none --format "{p}|{f}"`. */
  tree: string;
  /** Parsed output of `cargo metadata --format-version=1`. */
  metadata: unknown;
  /** Contents of `Cargo.lock`. */
  lock: string;
  /** Channel that `rust-toolchain.toml` pins. */
  toolchain: string;
  /** Workspace packages that the release ships. */
  packages?: readonly string[];
  reviewed: ReviewedNotices;
}

export interface GeneratedNotices {
  content: string;
  inventory: TargetInventory;
}

interface ShippedCrate {
  pkg: ShippedPackage;
  features: ReadonlySet<string>;
}

const USAGE = `Usage:
  third-party-notices.ts generate --target <target> --out <path> [--repo-root <dir>]
  third-party-notices.ts check (--target <target> | --all-targets) [--repo-root <dir>]
  third-party-notices.ts update-inventory [--repo-root <dir>]`;
const TREE_LINE_RE = /^(\S+) v(\S+)(?: \(.*\))?\|(\S*)(?: \(\*\))?$/;
const SQLITE_VERSION_RE = /^#define SQLITE_VERSION\s+"(\d+\.\d+\.\d+)"$/m;
const SQLITE_BLESSING = `The author disclaims copyright to this source code. In place of
a legal notice, here is a blessing:

   May you do good and not evil.
   May you find forgiveness for yourself and forgive others.
   May you share freely, never taking more than you give.`;

function parseTree(tree: string): Map<string, Set<string>> {
  const crates = new Map<string, Set<string>>();
  for (const line of tree.split("\n").filter(Boolean)) {
    const [, name, version, features] = TREE_LINE_RE.exec(line) ?? [];
    assert.ok(name && version, `Unrecognized cargo tree line: ${line}`);
    const key = `${name} ${version}`;
    const enabled = crates.get(key) ?? new Set();
    for (const feature of features ? features.split(",") : [])
      enabled.add(feature);
    crates.set(key, enabled);
  }

  return crates;
}

function resolvePackage(
  pkg: Record<string, unknown>,
  checksums: ReadonlyMap<string, string>,
): ShippedPackage {
  const name = text(pkg, "name");
  const version = text(pkg, "version");
  const source = text(pkg, "source");
  const checksum = checksums.get(`${name} ${version} ${source}`);
  assert.ok(checksum, `Cargo.lock has no checksum for ${name}@${version}`);

  return {
    name,
    version,
    source,
    checksum,
    license: optionalText(pkg, "license"),
    licenseFile: optionalText(pkg, "license_file"),
    authors: list(pkg, "authors").filter(
      (author) => typeof author === "string",
    ),
    repository: optionalText(pkg, "repository"),
    manifestPath: text(pkg, "manifest_path"),
  };
}

function resolveShippedCrates(input: NoticesInput): ShippedCrate[] {
  const metadata = jsonRecord(input.metadata);
  const workspace = new Set(list(metadata, "workspace_members"));
  const known = Map.groupBy(
    rows(metadata, "packages"),
    (pkg) => `${text(pkg, "name")} ${text(pkg, "version")}`,
  );
  const checksums = lockedChecksums(input.lock);

  return [...parseTree(input.tree)]
    .sort(([a], [b]) => (a < b ? -1 : 1))
    .flatMap(([key, features]): ShippedCrate[] => {
      const [pkg, ...rest] = known.get(key) ?? [];
      assert.ok(
        pkg && rest.length === 0,
        `cargo metadata does not uniquely resolve ${key}`,
      );

      return workspace.has(pkg.id)
        ? []
        : [{ pkg: resolvePackage(pkg, checksums), features }];
    });
}

function crateEntry(pkg: ShippedPackage, reviewed: ReviewedNotices) {
  return {
    name: pkg.name,
    version: pkg.version,
    license: pkg.license ?? `see \`${pkg.licenseFile}\``,
    details: [
      ...(pkg.authors.length ? [`Authors: ${pkg.authors.join(", ")}`] : []),
      ...(pkg.repository ? [`Repository: ${pkg.repository}`] : []),
    ],
    notices: readCrateNotices(pkg, reviewed),
  };
}

function libraryEntries(input: NoticesInput): NoticeEntry[] {
  const { channel, components } = input.reviewed.rustLibrary;
  assert.equal(
    channel,
    input.toolchain,
    "The Rust standard library notices cover another toolchain",
  );

  return components.map(({ name, version, license, files }) => {
    assertLicensed(
      `${name}@${version}`,
      license,
      files.map((file) => file.text),
    );

    return {
      name,
      version,
      license,
      details: [],
      notices: files.map((file) => ({
        kind: "Upstream file",
        label: file.url,
        text: file.text,
      })),
    };
  });
}

function bundledSqlite(crates: readonly ShippedCrate[]) {
  const crate = crates.find(
    ({ pkg, features }) =>
      pkg.name === "libsqlite3-sys" && features.has("bundled"),
  );
  if (!crate) return null;
  const root = realpathSync(dirname(crate.pkg.manifestPath));
  const source = decodeUtf8(readContained(root, "sqlite3/sqlite3.c"));
  const version = SQLITE_VERSION_RE.exec(source)?.[1];
  assert.ok(version, `No SQLite version in ${root}`);

  return {
    version,
    library: {
      name: `SQLite ${version}`,
      details: [
        "License: Public Domain",
        `Compiled by: ${crate.pkg.name}@${crate.pkg.version}`,
      ],
      text: SQLITE_BLESSING,
    },
  };
}

export function renderThirdPartyNotices(input: NoticesInput): GeneratedNotices {
  const {
    target,
    toolchain,
    reviewed,
    packages = SHIPPED_CARGO_PACKAGES,
  } = input;
  const crates = resolveShippedCrates(input);
  const sqlite = bundledSqlite(crates);
  const content = renderNoticesDocument({
    target,
    toolchain,
    packages,
    libraries: sqlite ? [sqlite.library] : [],
    rust: libraryEntries(input),
    crates: crates.map(({ pkg }) => crateEntry(pkg, reviewed)),
  });
  validateThirdPartyNotices(content, target, packages);

  return {
    content,
    inventory: {
      noticesSha256: sha256(content),
      crateCount: crates.length,
      sqliteVersion: sqlite?.version ?? null,
      crates: crates.map(({ pkg }) => ({
        name: pkg.name,
        version: pkg.version,
        source: pkg.source,
        checksum: pkg.checksum,
        license: pkg.license ?? null,
      })),
    },
  };
}

function cargo(repoRoot: string, args: readonly string[]): string {
  const result = spawnSync(
    "cargo",
    [...args, "--locked", "--offline", "--color", "never"],
    { cwd: repoRoot, encoding: "utf8", maxBuffer: 1 << 30 },
  );
  if (result.error) throw result.error;
  assert.equal(
    result.status,
    0,
    `cargo ${args[0]} failed:\n${result.stderr.trim()}`,
  );

  return result.stdout;
}

export function generateThirdPartyNotices(
  repoRoot: string,
  target: ReleaseTarget,
  packages: readonly string[] = currentBinaryInventory(repoRoot).packages,
): GeneratedNotices {
  const metadata: unknown = JSON.parse(
    cargo(repoRoot, [
      "metadata",
      "--format-version=1",
      "--filter-platform",
      target,
    ]),
  );
  const tree = cargo(repoRoot, [
    "tree",
    "--target",
    target,
    "-e",
    "normal",
    "--prefix",
    "none",
    "--format",
    "{p}|{f}",
    ...packages.flatMap((name) => ["-p", name]),
  ]);

  return renderThirdPartyNotices({
    target,
    tree,
    metadata,
    packages,
    lock: readFileSync(join(repoRoot, "Cargo.lock"), "utf8"),
    toolchain: readDependencyPins(repoRoot).toolchainChannel,
    reviewed: loadReviewedNotices(join(repoRoot, "packaging", "notices")),
  });
}

function generate(args: string[], repoRoot: string): void {
  const { values } = parseArgs({
    args,
    options: { target: { type: "string" }, out: { type: "string" } },
  });
  assert.ok(values.target && values.out, USAGE);
  const target = assertReleaseTarget(values.target);
  const { content } = generateThirdPartyNotices(repoRoot, target);
  const outPath = resolve(values.out);
  mkdirSync(dirname(outPath), { recursive: true });
  writeFileSync(outPath, content);
  console.log(outPath);
}

function check(args: string[], repoRoot: string): void {
  const { values } = parseArgs({
    args,
    options: { target: { type: "string" }, "all-targets": { type: "boolean" } },
  });
  const { target, "all-targets": all = false } = values;
  assert.ok(all === (target === undefined), USAGE);
  const selectedTargets = target
    ? [assertReleaseTarget(target)]
    : RELEASE_TARGETS;
  const { packages } = currentBinaryInventory(repoRoot);
  for (const selected of selectedTargets) {
    const { inventory } = generateThirdPartyNotices(
      repoRoot,
      selected,
      packages,
    );
    assertInventory(repoRoot, selected, inventory);
    console.log(`Third-party notices match the inventory for ${selected}`);
  }
}

function updateInventory(args: string[], repoRoot: string): void {
  parseArgs({ args, options: {} });
  const { packages } = updateBinaryInventory(repoRoot);
  const targets = Object.fromEntries(
    RELEASE_TARGETS.map((target) => [
      target,
      generateThirdPartyNotices(repoRoot, target, packages).inventory,
    ]),
  );
  const path = inventoryPath(repoRoot);
  writeFileSync(
    path,
    formatInventory({ ...readDependencyPins(repoRoot), targets }),
  );
  console.log(path);
}

function runCli([command = "", ...args]: readonly string[]): void {
  const run = new Map([
    ["generate", generate],
    ["check", check],
    ["update-inventory", updateInventory],
  ]).get(command);
  assert.ok(run, USAGE);
  const at = args.indexOf("--repo-root");
  const [, root] = at < 0 ? [] : args.splice(at, 2);
  assert.ok(at < 0 || root, USAGE);
  run(args, resolve(root ?? join(import.meta.dirname, "../..")));
}

if (import.meta.main) {
  try {
    runCli(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
