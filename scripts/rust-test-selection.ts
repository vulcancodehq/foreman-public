import { posix } from "node:path";

export type CargoTarget = {
  name: string;
  kind: readonly string[];
  src_path: string;
};

export type CargoPackage = {
  id: string;
  name: string;
  manifest_path: string;
  targets: readonly CargoTarget[];
};

export type CargoResolveNode = {
  id: string;
  deps: readonly { pkg: string }[];
};

export type CargoMetadata = {
  workspace_root: string;
  workspace_members: readonly string[];
  packages: readonly CargoPackage[];
  resolve: { nodes: readonly CargoResolveNode[] };
};

export type TargetDirectorySources = {
  mainSource: string;
  siblingSources: readonly { relPath: string; text: string }[];
};

export type ScopedRustTestTarget = {
  pkg: string;
  test: string;
  filters: string[];
};

export type RustTestPlan =
  | { kind: "none" }
  | { kind: "workspace"; reasons: string[] }
  | {
      kind: "scoped";
      packages: string[];
      targets: ScopedRustTestTarget[];
    };

export type TargetDirReader = (
  targetDir: string,
  mainPath: string,
) => TargetDirectorySources | undefined;

export type RustSelectionInput = {
  changedPaths: readonly string[];
  deletedPaths?: ReadonlySet<string>;
  metadata: CargoMetadata;
  readTargetDir?: TargetDirReader;
};

type WorkspacePackageInfo = {
  id: string;
  name: string;
  dir: string;
  testTargets: { name: string; srcPath: string; dirRoot: string | null }[];
};

type WorkspaceIndex = {
  packages: WorkspacePackageInfo[];
  byName: Map<string, WorkspacePackageInfo>;
  reverseDeps: Map<string, string[]>;
};

type TargetAccumulator = Map<
  string,
  { pkg: string; test: string; filters: Set<string> | null }
>;

type SelectionState = {
  workspaceReasons: string[];
  fullPackageSeeds: Set<string>;
  directPackages: Set<string>;
  targetMap: TargetAccumulator;
};

const WORKSPACE_EXACT_TRIGGERS = new Set([
  "Cargo.toml",
  "Cargo.lock",
  ".cargo/config.toml",
  "clippy.toml",
  "rust-toolchain.toml",
  ".node-version",
]);

const WORKSPACE_PREFIX_TRIGGERS = [
  "contract/",
  "scripts/qa/",
  "scripts/launchd/",
  "test/fixtures/state/",
];

const NON_CRATE_PACKAGE_TRIGGERS: readonly { path: string; pkg: string }[] = [
  { path: "packages/pair/skills/review-rubric.md", pkg: "foreman-reviewerd" },
  { path: "packages/pair/config.schema.json", pkg: "foreman-contract" },
  { path: "packages/pair/qa-assessment.schema.json", pkg: "foreman-contract" },
  { path: "docs/unattended.md", pkg: "foreman-coordinatord" },
];

function normalizePosixPath(path: string): string {
  return path.replaceAll("\\", "/");
}

function repoRelative(workspaceRoot: string, absolutePath: string): string {
  const root = normalizePosixPath(workspaceRoot).replace(/\/+$/, "");
  const full = normalizePosixPath(absolutePath);
  if (full.startsWith(`${root}/`)) return full.slice(root.length + 1);

  return posix.relative(root, full);
}

function buildWorkspaceIndex(metadata: CargoMetadata): WorkspaceIndex {
  const memberIds = new Set(metadata.workspace_members);
  const idToName = new Map<string, string>();
  const packages: WorkspacePackageInfo[] = [];

  for (const pkg of metadata.packages) {
    if (!memberIds.has(pkg.id)) continue;
    idToName.set(pkg.id, pkg.name);
    const manifestRel = repoRelative(
      metadata.workspace_root,
      pkg.manifest_path,
    );
    const dir = posix.dirname(manifestRel);
    const testTargets = pkg.targets
      .filter((target) => target.kind.includes("test"))
      .map((target) => {
        const srcPath = repoRelative(metadata.workspace_root, target.src_path);
        let dirRoot: string | null = null;
        if (srcPath.endsWith("/main.rs")) dirRoot = posix.dirname(srcPath);
        else if (srcPath.endsWith(".rs")) dirRoot = srcPath.slice(0, -3);

        return { name: target.name, srcPath, dirRoot };
      });
    packages.push({ id: pkg.id, name: pkg.name, dir, testTargets });
  }

  packages.sort((a, b) => b.dir.length - a.dir.length);
  const byName = new Map(packages.map((pkg) => [pkg.name, pkg]));
  const reverseDeps = new Map<string, string[]>(
    packages.map((pkg) => [pkg.name, []]),
  );

  for (const node of metadata.resolve.nodes) {
    const dependent = idToName.get(node.id);
    if (dependent === undefined) continue;
    for (const dep of node.deps) {
      const dependency = idToName.get(dep.pkg);
      if (dependency === undefined || dependency === dependent) continue;
      reverseDeps.get(dependency)?.push(dependent);
    }
  }

  return { packages, byName, reverseDeps };
}

function reverseClosure(
  roots: readonly string[],
  reverseDeps: ReadonlyMap<string, readonly string[]>,
): string[] {
  const visited = new Set<string>(roots);
  const queue = [...roots];
  while (queue.length > 0) {
    const current = queue.shift();
    if (current === undefined) break;
    for (const next of reverseDeps.get(current) ?? []) {
      if (visited.has(next)) continue;
      visited.add(next);
      queue.push(next);
    }
  }

  return [...visited].sort();
}

function stripRustComments(text: string): string {
  return text.replace(/\/\/[^\r\n]*|\/\*[\s\S]*?\*\//g, "");
}

function isDeclaredInRoot(modName: string, mainSource: string): boolean {
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(modName)) return false;

  return new RegExp(`\\bmod\\s+${modName}\\s*;`).test(
    stripRustComments(mainSource),
  );
}

function isStandaloneTestModule(
  modName: string,
  sources: TargetDirectorySources,
): boolean {
  const mainWithoutDecl = stripRustComments(sources.mainSource).replace(
    new RegExp(`\\bmod\\s+${modName}\\s*;`, "g"),
    "",
  );
  const wildcard = /\buse\s+(?:crate|super)::\*/;
  const ident = new RegExp(`\\b${modName}\\b`);
  if (wildcard.test(mainWithoutDecl) || ident.test(mainWithoutDecl)) {
    return false;
  }

  for (const sibling of sources.siblingSources) {
    const sameModule =
      sibling.relPath === `${modName}.rs` ||
      sibling.relPath.startsWith(`${modName}/`);
    if (sameModule) continue;
    const code = stripRustComments(sibling.text);
    if (wildcard.test(code) || ident.test(code)) return false;
  }

  return true;
}

function workspaceTriggerReason(path: string): string | null {
  if (WORKSPACE_EXACT_TRIGGERS.has(path)) return path;
  for (const prefix of WORKSPACE_PREFIX_TRIGGERS) {
    if (path.startsWith(prefix)) return path;
  }

  return null;
}

type TestPathClassification =
  { kind: "package" } | { kind: "target"; test: string; filter: string | null };

function classifyDirRootedTest(
  path: string,
  target: { name: string; srcPath: string; dirRoot: string },
  ctx: { deleted: boolean; readTargetDir?: TargetDirReader },
): TestPathClassification {
  if (ctx.deleted || !path.endsWith(".rs")) return { kind: "package" };
  const rel = path.slice(target.dirRoot.length + 1);
  const first = rel.split("/")[0] ?? "";
  const modName = first.endsWith(".rs") ? first.slice(0, -3) : first;
  const sources = ctx.readTargetDir?.(target.dirRoot, target.srcPath);
  if (sources === undefined || !isDeclaredInRoot(modName, sources.mainSource)) {
    return { kind: "package" };
  }

  return {
    kind: "target",
    test: target.name,
    filter: isStandaloneTestModule(modName, sources) ? `${modName}::` : null,
  };
}

function classifyIntegrationTestPath(
  path: string,
  pkg: WorkspacePackageInfo,
  ctx: { deleted: boolean; readTargetDir?: TargetDirReader },
): TestPathClassification {
  for (const target of pkg.testTargets) {
    if (path === target.srcPath) {
      return ctx.deleted
        ? { kind: "package" }
        : { kind: "target", test: target.name, filter: null };
    }
    if (target.dirRoot !== null && path.startsWith(`${target.dirRoot}/`)) {
      return classifyDirRootedTest(
        path,
        { name: target.name, srcPath: target.srcPath, dirRoot: target.dirRoot },
        ctx,
      );
    }
  }

  return { kind: "package" };
}

function recordTarget(
  map: TargetAccumulator,
  entry: { pkg: string; test: string; filter: string | null },
): void {
  const key = `${entry.pkg}\0${entry.test}`;
  const existing = map.get(key);
  if (existing === undefined) {
    map.set(key, {
      pkg: entry.pkg,
      test: entry.test,
      filters: entry.filter === null ? null : new Set([entry.filter]),
    });

    return;
  }
  if (entry.filter === null || existing.filters === null) {
    existing.filters = null;
  } else {
    existing.filters.add(entry.filter);
  }
}

function findOwnerPackage(
  path: string,
  packages: readonly WorkspacePackageInfo[],
): { owner: WorkspacePackageInfo; relInPkg: string } | undefined {
  for (const pkg of packages) {
    if (pkg.dir !== "." && path.startsWith(`${pkg.dir}/`)) {
      return { owner: pkg, relInPkg: path.slice(pkg.dir.length + 1) };
    }
  }
  const rootPkg = packages.find((pkg) => pkg.dir === ".");
  if (
    rootPkg !== undefined &&
    (path.startsWith("src/") ||
      path.startsWith("tests/") ||
      path === "build.rs")
  ) {
    return { owner: rootPkg, relInPkg: path };
  }

  return undefined;
}

function processChangedPath(
  rawPath: string,
  index: WorkspaceIndex,
  ctx: {
    deleted: ReadonlySet<string>;
    readTargetDir?: TargetDirReader;
    state: SelectionState;
  },
): void {
  const path = normalizePosixPath(rawPath);
  const wsReason = workspaceTriggerReason(path);
  if (wsReason !== null) {
    ctx.state.workspaceReasons.push(wsReason);

    return;
  }

  const explicit = NON_CRATE_PACKAGE_TRIGGERS.find((t) => t.path === path);
  if (explicit !== undefined) {
    if (index.byName.has(explicit.pkg)) {
      ctx.state.fullPackageSeeds.add(explicit.pkg);
    } else {
      ctx.state.workspaceReasons.push(path);
    }

    return;
  }

  const matched = findOwnerPackage(path, index.packages);
  if (matched === undefined) {
    if (path.startsWith("crates/")) ctx.state.workspaceReasons.push(path);

    return;
  }

  if (!matched.relInPkg.startsWith("tests/")) {
    ctx.state.fullPackageSeeds.add(matched.owner.name);

    return;
  }

  const result = classifyIntegrationTestPath(path, matched.owner, {
    deleted: ctx.deleted.has(path),
    readTargetDir: ctx.readTargetDir,
  });
  if (result.kind === "package") {
    ctx.state.directPackages.add(matched.owner.name);
  } else {
    recordTarget(ctx.state.targetMap, {
      pkg: matched.owner.name,
      test: result.test,
      filter: result.filter,
    });
  }
}

export function selectRustTests(input: RustSelectionInput): RustTestPlan {
  const index = buildWorkspaceIndex(input.metadata);
  const deleted = input.deletedPaths ?? new Set<string>();
  const state: SelectionState = {
    workspaceReasons: [],
    fullPackageSeeds: new Set<string>(),
    directPackages: new Set<string>(),
    targetMap: new Map(),
  };

  for (const rawPath of input.changedPaths) {
    processChangedPath(rawPath, index, {
      deleted,
      readTargetDir: input.readTargetDir,
      state,
    });
  }

  if (state.workspaceReasons.length > 0) {
    return {
      kind: "workspace",
      reasons: [...new Set(state.workspaceReasons)].sort(),
    };
  }

  const impactedPackages = new Set<string>([
    ...reverseClosure([...state.fullPackageSeeds], index.reverseDeps),
    ...state.directPackages,
  ]);
  if (
    index.packages.length > 0 &&
    impactedPackages.size >= index.packages.length
  ) {
    return { kind: "workspace", reasons: ["all workspace packages affected"] };
  }

  const targets: ScopedRustTestTarget[] = [...state.targetMap.values()]
    .filter((entry) => !impactedPackages.has(entry.pkg))
    .map((entry) => ({
      pkg: entry.pkg,
      test: entry.test,
      filters: entry.filters === null ? [] : [...entry.filters].sort(),
    }))
    .sort((a, b) => `${a.pkg}:${a.test}`.localeCompare(`${b.pkg}:${b.test}`));

  const sortedPackages = [...impactedPackages].sort();
  if (sortedPackages.length === 0 && targets.length === 0) {
    return { kind: "none" };
  }

  return { kind: "scoped", packages: sortedPackages, targets };
}

export function cargoTestCommands(plan: RustTestPlan): string[][] {
  if (plan.kind === "none") return [];
  if (plan.kind === "workspace") {
    return [["test", "--locked", "--workspace"]];
  }
  const commands: string[][] = [];
  if (plan.packages.length > 0) {
    const pkgFlags = plan.packages.flatMap((pkg) => ["-p", pkg]);
    commands.push(["test", "--locked", ...pkgFlags]);
  }
  for (const target of plan.targets) {
    const base = ["test", "--locked", "-p", target.pkg, "--test", target.test];
    commands.push(
      target.filters.length > 0 ? [...base, "--", ...target.filters] : base,
    );
  }

  return commands;
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isCargoMetadata(value: unknown): value is CargoMetadata {
  if (!isObjectRecord(value)) return false;

  return (
    typeof value.workspace_root === "string" &&
    Array.isArray(value.workspace_members) &&
    Array.isArray(value.packages) &&
    isObjectRecord(value.resolve) &&
    Array.isArray(value.resolve.nodes)
  );
}
