import { spawnSync } from "node:child_process";
import { existsSync, globSync, readFileSync } from "node:fs";
import {
  cargoTestCommands,
  selectRustTests,
  type CargoMetadata,
  type RustTestPlan,
  type TargetDirectorySources,
} from "./rust-test-selection.ts";

/**
 * Changed-scope pre-push Rust test runner (AGENTS.md "Changes and checks"):
 * computes the impacted Rust crates and leaf integration test targets against
 * the merge-base with `<base>` (default `origin/main`), failing closed to
 * `cargo test --locked --workspace` on workspace-wide or unmapped changes.
 * After a review fix, pass the last pushed head as `<base>`.
 * Run inside `foreman exec --slot build` whenever it executes `cargo test`.
 */
const rawArgs = process.argv.slice(2);
const dryRun = rawArgs.includes("--dry-run");
const positional = rawArgs.filter((arg) => arg !== "--dry-run");
if (positional.length > 1 || positional.some((arg) => arg.startsWith("-"))) {
  console.error("usage: pnpm test:rust:changed [<base>] [--dry-run]");
  process.exit(2);
}
const [base = "origin/main"] = positional;

function git(args: readonly string[], sep: "\n" | "\0"): string[] {
  const result = spawnSync("git", args, { encoding: "utf8" });
  if (result.status !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${result.stderr}`);
  }

  return result.stdout.split(sep).filter(Boolean);
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isCargoMetadata(value: unknown): value is CargoMetadata {
  return (
    isObjectRecord(value) &&
    typeof value.workspace_root === "string" &&
    Array.isArray(value.workspace_members) &&
    Array.isArray(value.packages) &&
    isObjectRecord(value.resolve) &&
    Array.isArray(value.resolve.nodes)
  );
}

function loadCargoMetadata(): CargoMetadata {
  const result = spawnSync(
    "cargo",
    ["metadata", "--locked", "--format-version=1"],
    { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
  );
  if (result.status !== 0) {
    const detail =
      result.stderr.trim() || (result.error?.message ?? "unknown error");
    throw new Error(`cargo metadata --locked failed: ${detail}`);
  }
  const parsed: unknown = JSON.parse(result.stdout);
  if (!isCargoMetadata(parsed)) {
    throw new Error("cargo metadata output did not match expected shape");
  }

  return parsed;
}

function readTargetDir(
  targetDir: string,
  mainPath: string,
): TargetDirectorySources | undefined {
  if (!existsSync(mainPath)) return undefined;
  const mainSource = readFileSync(mainPath, "utf8");
  const siblingPaths = globSync([`${targetDir}/**/*.rs`]).filter(
    (path) => path !== mainPath,
  );
  const siblingSources = siblingPaths.map((path) => ({
    relPath: path.slice(targetDir.length + 1),
    text: readFileSync(path, "utf8"),
  }));

  return { mainSource, siblingSources };
}

function formatPlanSummary(plan: RustTestPlan): string {
  if (plan.kind === "none") {
    return "# test:rust:changed: no Rust test targets impacted";
  }
  if (plan.kind === "workspace") {
    return `# test:rust:changed: full workspace (${plan.reasons.join(", ")})`;
  }
  const parts: string[] = [];
  if (plan.packages.length > 0) {
    parts.push(`packages=[${plan.packages.join(", ")}]`);
  }
  if (plan.targets.length > 0) {
    const desc = plan.targets.map((target) =>
      target.filters.length > 0
        ? `${target.pkg}::${target.test}(${target.filters.join(",")})`
        : `${target.pkg}::${target.test}`,
    );
    parts.push(`targets=[${desc.join(", ")}]`);
  }

  return `# test:rust:changed: scoped (${parts.join("; ")})`;
}

const [mergeBase] = git(["merge-base", base, "HEAD"], "\n");
if (mergeBase === undefined) throw new Error(`no merge-base with ${base}`);

const untracked = git(
  ["ls-files", "-z", "--others", "--exclude-standard"],
  "\0",
);
const diffChanged = git(
  ["diff", "-z", "--name-only", "--no-renames", mergeBase],
  "\0",
);
const diffDeleted = git(
  ["diff", "-z", "--name-only", "--no-renames", "--diff-filter=D", mergeBase],
  "\0",
);

const changedPaths = [...new Set([...diffChanged, ...untracked])];
const deletedPaths = new Set(diffDeleted);
const metadata = loadCargoMetadata();

const plan = selectRustTests({
  changedPaths,
  deletedPaths,
  metadata,
  readTargetDir,
});
const commands = cargoTestCommands(plan);
console.log(formatPlanSummary(plan));

if (plan.kind === "none") {
  process.exit(0);
}

for (const args of commands) {
  console.log(`$ cargo ${args.join(" ")}`);
  if (dryRun) continue;
  const result = spawnSync("cargo", args, { stdio: "inherit" });
  if (result.status !== 0) {
    process.exit(result.status ?? 1);
  }
}
