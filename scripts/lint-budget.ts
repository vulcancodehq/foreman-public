import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

type Diagnostic = {
  filename: string;
  severity: "error" | "warning";
  code: string;
  message: string;
  labels: Array<{ span: { line: number; column: number } }>;
};

function isReport(value: unknown): value is { diagnostics: Diagnostic[] } {
  return (
    typeof value === "object" &&
    value !== null &&
    "diagnostics" in value &&
    Array.isArray(value.diagnostics)
  );
}

function isBudget(value: unknown): value is Record<string, number> {
  return (
    typeof value === "object" &&
    value !== null &&
    Object.values(value).every((count) => typeof count === "number")
  );
}

const root = join(import.meta.dirname, "..");
const file = join(root, "scripts/lint-budget.json");
const lint = spawnSync(
  join(root, "node_modules/.bin/oxlint"),
  ["--type-aware", "--format=json", "test", "scripts", "contract", "packages"],
  { cwd: root, encoding: "utf8", maxBuffer: 1 << 30 },
);
const report: unknown = JSON.parse(lint.stdout);
if (!isReport(report))
  throw new Error(`oxlint printed no report: ${lint.stderr}`);
const { diagnostics } = report;
const counts = new Map<string, number>();
for (const { filename, severity } of diagnostics)
  if (severity === "warning")
    counts.set(filename, (counts.get(filename) ?? 0) + 1);
const sorted = Object.fromEntries(
  [...counts].sort(([a], [b]) => a.localeCompare(b)),
);

const budget: unknown = JSON.parse(readFileSync(file, "utf8"));
if (!isBudget(budget)) throw new Error(`${file} must map files to counts`);
const files = new Set([...counts.keys(), ...Object.keys(budget)]);
const over = [...files].filter(
  (name) => (counts.get(name) ?? 0) > (budget[name] ?? 0),
);
const under = [...files].filter(
  (name) => (counts.get(name) ?? 0) < (budget[name] ?? 0),
);
const shown = diagnostics.filter(
  (d) => d.severity === "error" || over.includes(d.filename),
);
for (const d of shown)
  console.error(
    `${d.filename}:${d.labels[0]?.span.line ?? 0}:${d.labels[0]?.span.column ?? 0}: ${d.severity} ${d.code}: ${d.message}`,
  );
for (const name of over)
  console.error(
    `${name}: ${counts.get(name) ?? 0} warnings, budget ${budget[name] ?? 0}; fix the new ones`,
  );
const failed = shown.some((d) => d.severity === "error") || over.length > 0;
const update = process.argv.includes("--update");
if (update && !failed)
  writeFileSync(file, `${JSON.stringify(sorted, null, 2)}\n`);
if (!update && under.length)
  console.error(
    `${under.length} files are under budget; lower it with \`pnpm lint:budget\``,
  );
process.exitCode = failed || (!update && under.length > 0) ? 1 : 0;
