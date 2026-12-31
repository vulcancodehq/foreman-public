import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { jsonRecord, readJsonRecord } from "../distribution/json.ts";
import {
  SEMVER_RE,
  assertReleaseTarget,
  type ReleaseTarget,
} from "./homebrew.ts";
import { list, rows, type Fields } from "./json-fields.ts";

export interface BinaryInventory {
  /** Cargo packages that a release builds, including the root helpers. */
  packages: readonly string[];
  /** Executables that a bundle installs under `bin/`. */
  nativeBinaries: readonly string[];
}

export const ROOT_HELPERS: readonly string[] = [
  "foreman-roles-helper",
  "foreman-rundir-helper",
  "vps-observe",
];

const UNRELEASED_PACKAGES: readonly string[] = ["foreman-e2e", "foreman-bench"];

const REPO_ROOT = resolve(import.meta.dirname, "../..");
const SNAPSHOT = "scripts/packaging/binary-inventory.json";
const IDENTIFIER_RE = /^[a-z0-9][a-z0-9-]*$/;
const KIND_RE = /^[a-z]+(?:-[a-z]+)*$/;
const USAGE = `Usage:
  binary-inventory.ts build --target <target> [--repo-root <dir>]
  binary-inventory.ts smoke --target <target> --version <version> [--repo-root <dir>]
  binary-inventory.ts update [--repo-root <dir>]`;

function identifiers(values: readonly unknown[], subject: string): string[] {
  const names = values.map((value) => {
    assert.ok(
      typeof value === "string" && IDENTIFIER_RE.test(value),
      `Invalid ${subject} name: ${JSON.stringify(value)}`,
    );

    return value;
  });
  assert.ok(names.length > 0, `No ${subject} names`);
  assert.equal(new Set(names).size, names.length, `Duplicate ${subject} name`);

  return names.sort();
}

function isBinary(target: Fields): boolean {
  const kinds = list(target, "kind");
  assert.ok(
    kinds.length > 0 &&
      kinds.every((kind) => typeof kind === "string" && KIND_RE.test(kind)),
    `Invalid target kind: ${JSON.stringify(kinds)}`,
  );

  return kinds.includes("bin");
}

function binaryNames(pkg: Fields): unknown[] {
  const targets = rows(pkg, "targets");
  assert.ok(targets.length > 0, `Package ${String(pkg.name)} has no targets`);

  return targets.filter(isBinary).map(({ name }) => name);
}

export function parseBinaryInventory(snapshot: Fields): BinaryInventory {
  assert.deepEqual(
    Object.keys(snapshot).sort(),
    ["nativeBinaries", "packages"],
    "Unexpected or missing binary inventory fields",
  );
  const packages = identifiers(list(snapshot, "packages"), "package");
  const nativeBinaries = identifiers(
    list(snapshot, "nativeBinaries"),
    "native binary",
  );
  for (const helper of ROOT_HELPERS) {
    assert.ok(packages.includes(helper), `Missing root helper: ${helper}`);
    assert.ok(
      !nativeBinaries.includes(helper),
      `Root helper listed as a native binary: ${helper}`,
    );
  }
  for (const name of UNRELEASED_PACKAGES)
    assert.ok(
      !packages.includes(name) && !nativeBinaries.includes(name),
      `Unreleased package listed for release: ${name}`,
    );

  return { packages, nativeBinaries };
}

/** Reads the output of `cargo metadata --no-deps`. */
export function deriveBinaryInventory(metadata: unknown): BinaryInventory {
  const packages = rows(jsonRecord(metadata), "packages");
  identifiers(
    packages.map(({ name }) => name),
    "package",
  );
  const programs = new Map(
    packages
      .map((pkg) => [String(pkg.name), binaryNames(pkg)] as const)
      .filter(([, binaries]) => binaries.length > 0),
  );
  identifiers([...programs.values()].flat(), "binary");
  for (const name of UNRELEASED_PACKAGES)
    assert.ok(programs.delete(name), `Missing unreleased package: ${name}`);
  for (const helper of ROOT_HELPERS)
    assert.deepEqual(
      programs.get(helper),
      [helper],
      `Root helper ${helper} must be a package with only that binary`,
    );

  return parseBinaryInventory({
    packages: [...programs.keys()],
    nativeBinaries: [...programs.values()]
      .flat()
      .filter((name) => !ROOT_HELPERS.includes(String(name))),
  });
}

/** Reads the committed snapshot of a checkout without running Cargo. */
export function readBinaryInventory(repoRoot = REPO_ROOT): BinaryInventory {
  const path = join(repoRoot, SNAPSHOT);
  try {
    return parseBinaryInventory(readJsonRecord(path));
  } catch (cause) {
    throw new Error(
      `Invalid ${path}: ${cause instanceof Error ? cause.message : String(cause)}\nRun \`node scripts/packaging/binary-inventory.ts update\` and review the change`,
      { cause },
    );
  }
}

function liveBinaryInventory(repoRoot: string): BinaryInventory {
  const metadata = execFileSync(
    "cargo",
    ["metadata", "--locked", "--no-deps", "--format-version", "1"],
    {
      cwd: repoRoot,
      encoding: "utf8",
      maxBuffer: 1 << 28,
      stdio: ["ignore", "pipe", "inherit"],
    },
  );

  return deriveBinaryInventory(JSON.parse(metadata));
}

/** Refuses a workspace whose binaries differ from the committed snapshot. */
export function currentBinaryInventory(repoRoot: string): BinaryInventory {
  const reviewed = readBinaryInventory(repoRoot);
  const live = liveBinaryInventory(repoRoot);
  assert.ok(
    isDeepStrictEqual(live, reviewed),
    `${SNAPSHOT} is out of date; review the change, then run \`node scripts/packaging/third-party-notices.ts update-inventory\`:\nreviewed ${JSON.stringify(reviewed)}\nfound ${JSON.stringify(live)}`,
  );

  return live;
}

export function updateBinaryInventory(repoRoot: string): BinaryInventory {
  const live = liveBinaryInventory(repoRoot);
  writeFileSync(join(repoRoot, SNAPSHOT), `${JSON.stringify(live, null, 2)}\n`);

  return live;
}

export function releaseBuildArgs(
  { packages }: BinaryInventory,
  target: ReleaseTarget,
): string[] {
  return [
    "build",
    "--locked",
    "--release",
    "--target",
    target,
    ...packages.flatMap((name) => ["-p", name]),
  ];
}

export function smokeCheckBinaries(
  { nativeBinaries }: BinaryInventory,
  directory: string,
  version: string,
): void {
  assert.match(version, SEMVER_RE, `Invalid semver: ${version}`);

  const output = (name: string, args: readonly string[]) =>
    execFileSync(join(directory, name), args, { encoding: "utf8" }).trimEnd();

  for (const name of nativeBinaries) {
    if (name === "foreman") {
      const reported = jsonRecord(
        JSON.parse(output(name, ["--version", "--json"])),
      );
      assert.equal(reported.version, version, "foreman has the wrong version");
    } else {
      const reported = output(name, ["--version"]);
      assert.equal(
        reported,
        `${name} ${version}`,
        `${name} has the wrong version`,
      );
    }
    console.log(`${name} ${version}`);
  }
}

function runCli([command, ...args]: readonly string[]): void {
  const { values } = parseArgs({
    args,
    options: {
      target: { type: "string" },
      version: { type: "string" },
      "repo-root": { type: "string" },
    },
  });
  const { version, "repo-root": root = REPO_ROOT } = values;
  assert.ok(root, USAGE);
  const repoRoot = resolve(root);
  if (command === "update") {
    assert.ok(values.target === undefined && version === undefined, USAGE);
    updateBinaryInventory(repoRoot);
    console.log(join(repoRoot, SNAPSHOT));

    return;
  }
  assert.ok(
    values.target &&
      (command === "smoke" ? version : command === "build" && !version),
    USAGE,
  );
  const target = assertReleaseTarget(values.target);
  const inventory = currentBinaryInventory(repoRoot);
  if (version)
    smokeCheckBinaries(
      inventory,
      join(repoRoot, "target", target, "release"),
      version,
    );
  else
    execFileSync("cargo", releaseBuildArgs(inventory, target), {
      cwd: repoRoot,
      stdio: "inherit",
    });
}

if (import.meta.main) {
  try {
    runCli(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
