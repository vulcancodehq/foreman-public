import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, isAbsolute, join, relative, sep } from "node:path";
import { isRecord } from "./distribution/json.ts";

const root = join(import.meta.dirname, "..");
export const impactMapPath = "verification/impact-map.yaml";

type PathMatch = { exact: string } | { prefix: string };
type PathRule = PathMatch & { suites: string[] };
type WorkspaceCrate = { name: string; manifest_path: string };

function scalar(value: string): unknown {
  if (value.startsWith("[") && value.endsWith("]")) {
    const list = value.slice(1, -1).trim();

    return list ? list.split(",").map((item) => scalar(item.trim())) : [];
  }
  if (value === "1" || value.startsWith('"')) return JSON.parse(value);
  assert(
    /^(?!\.\d)[a-z._/][a-z0-9._/-]*$/i.test(value) &&
      !/^(?:true|false|null|\.inf|\.nan)$/i.test(value),
    `Unsupported impact map scalar ${JSON.stringify(value)}`,
  );

  return value;
}

export function parseImpactMap(source: string): unknown {
  assert(!source.includes("\t"), "Tabs are unsupported in the impact map");
  const rows = source
    .split(/\r?\n/)
    .flatMap((line) => {
      if (!line.trim() || line.trimStart().startsWith("#")) return [];
      const nested = /^( *)- ([a-z0-9_][a-z0-9_-]*:.*)$/.exec(line);

      return nested ? [`${nested[1]}-`, `${nested[1]}  ${nested[2]}`] : [line];
    })
    .map((line) => {
      const entry = /^( *)(-|[a-z0-9_][a-z0-9_-]*:)(?: (.+))?$/;
      const [, spaces, key, value] = entry.exec(line.trimEnd()) ?? [];
      assert(key, `Invalid impact map entry ${line}`);

      return { depth: spaces?.length, key: key.replace(/:$/, ""), value };
    });
  let cursor = 0;

  function block(depth: number): unknown {
    const entries: [string, unknown][] = [];
    for (let row = rows[cursor]; row?.depth === depth; row = rows[cursor]) {
      cursor++;
      entries.push([
        row.key,
        row.value === undefined ? block(depth + 2) : scalar(row.value),
      ]);
    }
    const fields = new Map(entries);
    if (fields.size === 1 && fields.has("-"))
      return entries.map(([, value]) => value);
    assert(
      fields.size && entries.length === fields.size && !fields.has("-"),
      "Invalid impact map block",
    );

    return Object.fromEntries(fields);
  }

  const map = block(0);
  assert.equal(cursor, rows.length, "Invalid impact map indentation");

  return map;
}

export function loadImpactMap(repoRoot = root): unknown {
  return parseImpactMap(readFileSync(join(repoRoot, impactMapPath), "utf8"));
}

export function strings(value: unknown, label: string): string[] {
  assert(
    Array.isArray(value) && value.every((item) => typeof item === "string"),
    `Expected strings in ${label}`,
  );

  return value;
}

export function relativePath(path: string): boolean {
  return (
    !/^[a-z]:|[\\\0]/i.test(path) &&
    path
      .split("/")
      .every((part) => part !== "" && part !== "." && part !== "..")
  );
}

function checkedPath(path: unknown, kind: "prefix" | "exact"): string {
  assert(typeof path === "string", `Expected a relative ${kind} path`);
  if (kind === "prefix")
    assert(path.endsWith("/"), `Prefix ${path} must end with /`);
  assert(
    relativePath(kind === "prefix" ? path.slice(0, -1) : path),
    `Invalid ${kind} path ${JSON.stringify(path)}`,
  );

  return path;
}

export function matches(path: string, rule: PathMatch): boolean {
  return "exact" in rule ? path === rule.exact : path.startsWith(rule.prefix);
}

function pathRule(value: unknown): PathRule {
  assert(
    isRecord(value) && Object.keys(value).length === 2,
    "Expected one match and suites per path rule",
  );
  const suites = strings(value.suites, "path suites");
  assert(suites.length, "Path rules must select at least one suite");

  return "exact" in value
    ? { exact: checkedPath(value.exact, "exact"), suites }
    : { prefix: checkedPath(value.prefix, "prefix"), suites };
}

function checkCoverage(
  expected: Iterable<string>,
  actual: Iterable<string>,
  label: string,
): void {
  const expectedSet = new Set(expected);
  const actualSet = new Set(actual);
  for (const id of expectedSet)
    if (!actualSet.has(id)) throw new Error(`Missing ${label} ${id}`);
  for (const id of actualSet)
    if (!expectedSet.has(id)) throw new Error(`Unknown ${label} ${id}`);
}

export function crateDirectories(
  packages: readonly WorkspaceCrate[],
  repoRoot: string,
) {
  return packages.map(({ name, manifest_path }) => {
    const dir = relative(repoRoot, dirname(manifest_path)).split(sep).join("/");
    assert(
      isAbsolute(manifest_path) && relativePath(dir),
      `Workspace crate ${name} must be in a subdirectory of ${repoRoot}`,
    );

    return { name, prefix: `${dir}/` };
  });
}

function docsRules(value: Record<string, unknown>, runtime: PathMatch[]) {
  checkCoverage(["exact", "prefixes"], Object.keys(value), "docs_only key");
  const exact = strings(value.exact, "docs_only.exact").map((path) =>
    checkedPath(path, "exact"),
  );
  const prefixes = strings(value.prefixes, "docs_only.prefixes").map((path) =>
    checkedPath(path, "prefix"),
  );
  for (const rule of runtime) {
    const path = "exact" in rule ? rule.exact : rule.prefix;
    const overlap =
      exact.find((doc) => matches(doc, rule)) ??
      prefixes.find(
        (prefix) => path.startsWith(prefix) || matches(prefix, rule),
      );
    if (overlap)
      throw new Error(`docs_only ${overlap} overlaps runtime path ${path}`);
  }

  return { exact, prefixes };
}

function suiteIds(value: unknown): string[] {
  const suites = strings(value, "suites");
  const valid = suites.every((suite) =>
    /^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(suite),
  );
  assert(
    valid && suites.length && suites.length === new Set(suites).size,
    "Expected unique kebab-case suite IDs",
  );

  return suites;
}

export function validateImpactMap(
  value: unknown,
  packages: readonly WorkspaceCrate[],
  repoRoot = root,
) {
  assert(isRecord(value), "Expected an impact map object");
  const keys = [
    "version",
    "suites",
    "default_unmapped_suites",
    "docs_only",
    "crates",
    "paths",
  ];
  checkCoverage(keys, Object.keys(value), "impact map key");
  const { version, default_unmapped_suites } = value;
  assert(
    version === 1 && default_unmapped_suites === "all",
    "Expected a version 1 impact map with default_unmapped_suites set to all",
  );
  assert(
    isRecord(value.crates) &&
      isRecord(value.docs_only) &&
      Array.isArray(value.paths),
    "Invalid impact map rules",
  );
  const suites = suiteIds(value.suites);
  const crates = Object.fromEntries(
    Object.entries(value.crates).map(([name, ids]) => [
      name,
      strings(ids, name),
    ]),
  );
  checkCoverage(
    packages.map((pkg) => pkg.name),
    Object.keys(crates),
    "workspace crate",
  );

  const paths = value.paths.map(pathRule);
  const docs_only = docsRules(value.docs_only, [
    ...crateDirectories(packages, repoRoot),
    ...paths,
  ]);
  checkCoverage(
    suites,
    [...Object.values(crates), ...paths.map((rule) => rule.suites)].flat(),
    "suite",
  );

  return { version, default_unmapped_suites, suites, crates, paths, docs_only };
}
