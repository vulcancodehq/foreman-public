import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { isRecord } from "./distribution/json.ts";
import {
  crateDirectories,
  impactMapPath,
  loadImpactMap,
  matches,
  parseImpactMap,
  relativePath,
  strings,
  validateImpactMap,
} from "./impact-map.ts";
import {
  extractMemberPackageName,
  extractWorkspaceMembers,
  updateCargoLockWorkspaceVersions,
  updateCargoTomlVersion,
} from "./packaging/cargo-version.ts";

export { loadImpactMap, validateImpactMap };

const root = join(import.meta.dirname, "..");
const semver = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$/;
const releaseFiles = new Set(["Cargo.lock", "Cargo.toml", "package.json"]);
const regularModes = new Set(["000000", "100644", "100755"]);
const regularBeforeModes = new Set([...regularModes].map((mode) => `:${mode}`));

type WorkspacePackage = {
  id: string;
  name: string;
  manifest_path: string;
  dependencies: unknown[];
};
type Range = {
  baseRef: string;
  headRef: string;
  readFile: (ref: string, path: string) => string;
};
type Input = {
  files: readonly string[];
  repoRoot?: string;
  range?: Range;
  nonRegularFiles?: ReadonlySet<string>;
};

export function workspacePackages(metadata: unknown): WorkspacePackage[] {
  assert(
    isRecord(metadata) && Array.isArray(metadata.packages),
    "Invalid Cargo metadata",
  );
  const members = new Set(
    strings(metadata.workspace_members, "workspace_members"),
  );
  const packages = metadata.packages.filter(
    (pkg: unknown): pkg is WorkspacePackage =>
      isRecord(pkg) &&
      typeof pkg.id === "string" &&
      typeof pkg.name === "string" &&
      typeof pkg.manifest_path === "string" &&
      Array.isArray(pkg.dependencies) &&
      members.delete(pkg.id),
  );
  assert(
    packages.length && !members.size,
    "Incomplete Cargo workspace metadata",
  );

  return packages;
}

export function buildReverseDeps(
  packages: readonly WorkspacePackage[],
): Map<string, Set<string>> {
  const reverse = new Map(packages.map((pkg) => [pkg.name, new Set<string>()]));
  for (const pkg of packages)
    for (const dep of pkg.dependencies) {
      assert(
        isRecord(dep) && typeof dep.name === "string",
        `Invalid Cargo dependency for ${pkg.name}`,
      );
      if (dep.source == null && (dep.kind == null || dep.kind === "build"))
        reverse.get(dep.name)?.add(pkg.name);
    }

  return reverse;
}

function isVersion(value: unknown): value is string {
  return typeof value === "string" && semver.test(value);
}

function workspaceVersion(toml: string): string {
  const section =
    toml.split(/^\[workspace\.package\][ \t]*\r?\n/m)[1]?.split(/^\[/m)[0] ??
    "";
  const version = /^version[ \t]*=[ \t]*"([^"]+)"[ \t]*$/m.exec(section)?.[1];
  assert(isVersion(version), "Invalid Cargo workspace version");

  return version;
}

function packageVersionOnly(before: string, after: string): boolean {
  const base: unknown = JSON.parse(before);
  const head: unknown = JSON.parse(after);
  if (!isRecord(base) || !isRecord(head)) return false;
  const { version: oldVersion, ...oldFields } = base;
  const { version: newVersion, ...newFields } = head;

  return (
    isVersion(oldVersion) &&
    isVersion(newVersion) &&
    oldVersion !== newVersion &&
    isDeepStrictEqual(oldFields, newFields)
  );
}

function releaseOnly(
  path: string,
  { baseRef, headRef, readFile }: Range,
): boolean {
  try {
    const before = readFile(baseRef, path);
    const after = readFile(headRef, path);
    if (before === after) return false;
    if (path === "package.json") return packageVersionOnly(before, after);
    if (path === "Cargo.toml") {
      const version = workspaceVersion(after);

      return (
        workspaceVersion(before) !== version &&
        updateCargoTomlVersion(before, version) === after
      );
    }
    const cargoToml = readFile(headRef, "Cargo.toml");
    const members = extractWorkspaceMembers(cargoToml).sort();
    const previousMembers = extractWorkspaceMembers(
      readFile(baseRef, "Cargo.toml"),
    ).sort();
    if (!isDeepStrictEqual(members, previousMembers)) return false;

    const memberNames = (ref: string) =>
      members.map((member) => {
        assert(relativePath(member), `Invalid workspace member ${member}`);

        return extractMemberPackageName(readFile(ref, `${member}/Cargo.toml`));
      });

    const names = memberNames(headRef);

    return (
      isDeepStrictEqual(names, memberNames(baseRef)) &&
      updateCargoLockWorkspaceVersions(
        before,
        names,
        workspaceVersion(cargoToml),
      ) === after
    );
  } catch {
    return false;
  }
}

function crateMatcher(packages: readonly WorkspacePackage[], repoRoot: string) {
  const reverse = buildReverseDeps(packages);
  const dirs = crateDirectories(packages, repoRoot).sort(
    (a, b) => b.prefix.length - a.prefix.length,
  );

  return (path: string) => {
    const crate = dirs.find(({ prefix }) => path.startsWith(prefix));
    if (!crate) return [];
    const closure = new Set([crate.name]);
    for (const name of closure)
      for (const downstream of reverse.get(name) ?? []) closure.add(downstream);

    return [...closure].sort();
  };
}

type ImpactMap = ReturnType<typeof validateImpactMap>;
type FileImpact = { path: string; suites: string[] } & (
  | { kind: "crate"; crates: string[] }
  | { kind: "docs_only" | "release_metadata" | "path" | "unmapped_fail_closed" }
);

function fileClassifier(
  map: ImpactMap,
  cratesFor: ReturnType<typeof crateMatcher>,
  { range, nonRegularFiles = new Set<string>() }: Input,
) {
  return (path: string): FileImpact => {
    const unmapped: FileImpact = {
      path,
      kind: "unmapped_fail_closed",
      suites: map.suites,
    };
    if (nonRegularFiles.has(path) || !relativePath(path)) return unmapped;
    if (releaseFiles.has(path)) {
      if (range && releaseOnly(path, range))
        return { path, kind: "release_metadata", suites: [] };

      return unmapped;
    }
    if (
      map.docs_only.exact.includes(path) ||
      map.docs_only.prefixes.some((prefix) => path.startsWith(prefix))
    )
      return { path, kind: "docs_only", suites: [] };
    const crates = cratesFor(path);
    if (crates.length)
      return {
        path,
        kind: "crate",
        crates,
        suites: crates.flatMap((name) => map.crates[name] ?? map.suites),
      };
    const rules = map.paths.filter((rule) => matches(path, rule));

    return rules.length
      ? {
          path,
          kind: "path",
          suites: rules.flatMap((rule) => rule.suites),
        }
      : unmapped;
  };
}

export function evaluateImpact(
  map: ImpactMap,
  packages: readonly WorkspacePackage[],
  input: Input,
) {
  const classify = fileClassifier(
    map,
    crateMatcher(packages, input.repoRoot ?? root),
    input,
  );
  const files = [...new Set(input.files)]
    .sort()
    .map(classify)
    .map((file) => ({
      ...file,
      suites: map.suites.filter((suite) => file.suites.includes(suite)),
    }));
  const selected = new Set(files.flatMap((file) => file.suites));
  const floor_suites = map.suites.filter((suite) => selected.has(suite));

  return {
    files,
    floor_suites,
    skip_e2e: !floor_suites.length,
    unmapped_files: files
      .filter((file) => file.kind === "unmapped_fail_closed")
      .map((file) => file.path),
    ignored_release_metadata: files
      .filter((file) => file.kind === "release_metadata")
      .map((file) => file.path),
  };
}

function run(cmd: string, args: string[], cwd: string): string {
  return execFileSync(cmd, args, {
    cwd,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"],
  });
}

function commitAt(repoRoot: string, ref: string): string {
  const args = ["rev-parse", "--verify", "--quiet", "--end-of-options"];

  return run("git", [...args, `${ref}^{commit}`], repoRoot).trim();
}

export function gitRange(repoRoot: string, base: string, head: string): Input {
  const baseRef = commitAt(repoRoot, base);
  const headRef = commitAt(repoRoot, head);

  const git = (...args: string[]) => run("git", args, repoRoot);

  const flags = ["--raw", "-z", "--no-renames", "--ignore-submodules=none"];
  const diff = git("diff", ...flags, baseRef, headRef, "--").split("\0");
  const unchangedModes = new Map<string, boolean>();
  const nonRegularFiles = new Set<string>();
  for (let index = 0; index + 1 < diff.length; index += 2) {
    const [before = "", after = ""] = (diff[index] ?? "").split(" ");
    const path = diff[index + 1];
    assert(path, "Invalid path in Git diff");
    if (!regularBeforeModes.has(before) || !regularModes.has(after))
      nonRegularFiles.add(path);
    unchangedModes.set(
      path,
      before === `:${after}` && (after === "100644" || after === "100755"),
    );
  }

  const readFile = (ref: string, path: string) => {
    assert(
      !releaseFiles.has(path) || unchangedModes.get(path) !== false,
      `File type or mode changed for ${path}`,
    );

    return git("show", `${ref}:${path}`);
  };

  return {
    repoRoot,
    files: [...unchangedModes.keys()],
    nonRegularFiles,
    range: { baseRef, headRef, readFile },
  };
}

function options() {
  const { values } = parseArgs({
    options: {
      validate: { type: "boolean" },
      json: { type: "boolean" },
      repo: { type: "string" },
      metadata: { type: "string" },
      map: { type: "string" },
      base: { type: "string" },
      head: { type: "string" },
      files: { type: "string" },
      file: { type: "string", multiple: true },
    },
  });
  const { base, head, validate, files, file } = values;
  const modes = [
    validate,
    base !== undefined,
    files !== undefined || file !== undefined,
  ];
  assert(
    modes.filter(Boolean).length === 1 &&
      (base === undefined) === (head === undefined),
    "Use one of --validate, --base and --head, or --files and/or --file",
  );

  const refs =
    base !== undefined && head !== undefined
      ? ([base, head] as const)
      : undefined;
  const explicitFiles = [...(files?.split(",") ?? []), ...(file ?? [])];

  return { ...values, refs, explicitFiles };
}

function readWorkspace(
  repoRoot: string,
  metadataPath: string | undefined,
  range?: Range,
) {
  if (metadataPath !== undefined)
    return workspacePackages(JSON.parse(readFileSync(metadataPath, "utf8")));
  if (range)
    assert(
      range.headRef === commitAt(repoRoot, "HEAD"),
      "Live Cargo metadata requires --head to match HEAD. Supply --metadata for another head.",
    );
  const args = ["metadata", "--locked", "--no-deps", "--format-version=1"];

  return workspacePackages(JSON.parse(run("cargo", args, repoRoot)));
}

/**
 * Evaluates a range with the impact map and crates of the checkout at
 * `repoRoot`, so the evaluated commit cannot exempt itself.
 */
export function evaluateTrustedRange(
  base: string,
  head: string,
  { repoRoot = root, metadata }: { repoRoot?: string; metadata?: string } = {},
) {
  const packages = readWorkspace(repoRoot, metadata);
  const map = validateImpactMap(loadImpactMap(repoRoot), packages, repoRoot);
  const range = gitRange(repoRoot, base, head);

  return { suites: map.suites, ...evaluateImpact(map, packages, range) };
}

function readImpactMap(
  repoRoot: string,
  mapPath: string | undefined,
  range?: Range,
): unknown {
  if (mapPath !== undefined)
    return parseImpactMap(readFileSync(mapPath, "utf8"));

  return range
    ? parseImpactMap(range.readFile(range.headRef, impactMapPath))
    : loadImpactMap(repoRoot);
}

function main(): void {
  const args = options();
  const repoRoot = realpathSync(args.repo ?? root);
  const input: Input = args.refs
    ? gitRange(repoRoot, ...args.refs)
    : { repoRoot, files: args.explicitFiles };
  const { range } = input;
  const packages = readWorkspace(repoRoot, args.metadata, range);
  const source = readImpactMap(repoRoot, args.map, range);
  const map = validateImpactMap(source, packages, repoRoot);
  if (args.validate) {
    console.log(
      args.json ? JSON.stringify({ valid: true }) : "Impact map is valid",
    );

    return;
  }
  const result = evaluateImpact(map, packages, input);
  const summary = result.skip_e2e
    ? "No Tier 3 suites required"
    : `Run Tier 3 suites ${result.floor_suites.join(", ")}`;
  console.log(args.json ? JSON.stringify(result) : summary);
}

if (import.meta.main) {
  try {
    main();
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
