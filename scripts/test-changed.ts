import { spawnSync } from "node:child_process";
import { existsSync, globSync, readFileSync } from "node:fs";
import { relative, resolve } from "node:path";
import { inventoryTestsForPaths } from "./test-selection.ts";

/**
 * The pre-push test selection (AGENTS.md "Changes and checks"): the test files this branch
 * adds or edits against its merge-base with the base (default `origin/main`), committed or
 * not, any files passed after the base, the path-triggered inventory tests, direct importers
 * of changed test support, and the always-run invariant tests below.
 * After a review fix, pass the last pushed head as the base to run only what changed since.
 * The `check` on `main` runs every suite.
 */
const invariants = [
  "test/docs.test.ts",
  "test/workspace.test.ts",
  "test/coordinator-enforcers.test.ts",
  "test/skill.test.ts",
];

const [base = "origin/main", ...listed] = process.argv.slice(2);
const extra = listed.map((path) => relative(process.cwd(), resolve(path)));

function git(...args: string[]): string[] {
  const result = spawnSync("git", args, { encoding: "utf8" });
  if (result.status !== 0)
    throw new Error(`git ${args.join(" ")} failed: ${result.stderr}`);

  return result.stdout.split("\n").filter(Boolean);
}

const [mergeBase] = git("merge-base", base, "HEAD");
if (mergeBase === undefined) throw new Error(`no merge-base with ${base}`);

const untracked = git("ls-files", "--others", "--exclude-standard");
const changed = [
  ...git("diff", "--name-only", "--diff-filter=d", mergeBase),
  ...untracked,
];
const inventoryPaths = [
  ...git("diff", "--name-only", "--no-renames", mergeBase),
  ...untracked,
];
const supportChanged = inventoryPaths.some((path) =>
  path.startsWith("test/support/"),
);
const sources = supportChanged
  ? globSync(["test/*.test.ts"]).map((path) => ({
      path,
      text: readFileSync(path, "utf8"),
    }))
  : [];
const triggered = inventoryTestsForPaths(inventoryPaths, sources);
const selected = [
  ...new Set([...changed, ...extra, ...triggered, ...invariants]),
].filter((path) => /\.test\.(?:ts|mjs)$/.test(path) && existsSync(path));

const parsedSerial: unknown = JSON.parse(
  readFileSync("test/support/serial-files.json", "utf8"),
);
if (
  !Array.isArray(parsedSerial) ||
  !parsedSerial.every((file) => typeof file === "string")
)
  throw new Error("test/support/serial-files.json must list file paths");
const serialFiles: string[] = parsedSerial;
const runner = "scripts/test-runner.ts";
const suites = [
  {
    label: "repo",
    cwd: ".",
    hermetic: "./test/support/hermetic.ts",
    owns: (path: string) =>
      path.startsWith("test/") && !path.startsWith("test/hosts/"),
  },
  {
    label: "workflow",
    cwd: "packages/workflow",
    hermetic: "./tests/hermetic.mjs",
    owns: (path: string) => path.startsWith("packages/workflow/tests/"),
  },
];
type Step = { label: string; cwd: string; args: string[]; count: number };
const steps: Step[] = [];
for (const suite of suites) {
  const files = selected.filter(suite.owns);

  const local = (file: string) => relative(suite.cwd, file);

  const root = relative(suite.cwd, runner);
  for (const serial of [false, true]) {
    const group = files.filter((file) => serialFiles.includes(file) === serial);
    if (!group.length) continue;
    steps.push({
      label: serial ? `${suite.label} (serial)` : suite.label,
      cwd: suite.cwd,
      args: [
        root,
        "--import",
        suite.hermetic,
        ...(serial ? ["--test-concurrency=1"] : []),
        ...group.map(local),
      ],
      count: group.length,
    });
  }
}

const failed: string[] = [];
for (const step of steps) {
  console.log(`\n# ${step.label}: ${step.count} file(s)`);
  const result = spawnSync(process.execPath, step.args, {
    cwd: step.cwd,
    stdio: "inherit",
  });
  if (result.status !== 0) failed.push(step.label);
}
if (failed.length) {
  console.error(`\ntest:changed failed: ${failed.join(", ")}`);
  process.exit(1);
}
