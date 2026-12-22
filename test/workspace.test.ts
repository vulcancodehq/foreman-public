import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  cpSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { isAbsolute, join, relative, resolve } from "node:path";
import { test } from "node:test";
import { embedStages } from "../scripts/distribution/stages.ts";

const root = resolve(import.meta.dirname, "..");
const pair = join(root, "packages/pair");
const workflow = join(root, "packages/workflow");

function files(directory: string): string[] {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    if (entry.name === "node_modules") return [];
    const path = join(directory, entry.name);

    return entry.isDirectory() ? files(path) : [path];
  });
}

for (const packageRoot of [pair, workflow]) {
  test(`${relative(root, packageRoot)} inventories every asset and preserves verbatim source blobs`, () => {
    const provenance = readFileSync(join(packageRoot, "PROVENANCE.md"), "utf8");
    const rows = [
      ...provenance.matchAll(
        /\|\s*`(packages\/(?:pair|workflow)\/[^`]+)`\s*\|\s*`([^`]+)`\s*\|\s*`([a-f0-9]{40})`\s*\|\s*(verbatim|adapted)\s*\|/g,
      ),
    ];
    assert.ok(rows.length > 0);
    const recorded = rows.map((row) => row[1]!);
    assert.equal(new Set(recorded).size, recorded.length);
    for (const row of rows) {
      const bytes = readFileSync(join(root, row[1]!));
      if (row[4] === "verbatim") {
        const blob = createHash("sha1")
          .update(`blob ${bytes.length}\0`)
          .update(bytes)
          .digest("hex");
        assert.equal(blob, row[3], row[1]!);
      }
    }
    assert.deepEqual(
      files(packageRoot)
        .map((path) => relative(root, path))
        .filter(
          (path) =>
            !["PROVENANCE.md", "README.md", "package.json"].includes(
              relative(packageRoot, join(root, path)),
            ),
        )
        .sort(),
      recorded.sort(),
    );
  });
}

function specifiers(text: string): string[] {
  return [
    ...text.matchAll(
      /\b(?:from\s*|import\s*(?:\(\s*)?|require\s*\(\s*|(?:import\.meta|require)\s*\.resolve\s*\(\s*)["']([^"']+)["']/g,
    ),
  ].map((match) => match[1]!);
}

function localLinks(text: string): string[] {
  return [
    ...text.matchAll(/\[[^\]\n]*\]\(\s*(<[^>\n]+>|[^\s)]+)/g),
    ...text.matchAll(/^ {0,3}\[[^\]\n]+\]:\s*(<[^>\n]+>|\S+)/gm),
  ].flatMap(([, href = ""]) => {
    const target = href.replace(/^<|>$/g, "");
    if (/^(?:[a-z][a-z0-9+.-]*:|#|\/\/)/i.test(target)) return [];

    return [decodeURIComponent(target.split(/[?#]/, 1)[0] ?? "")];
  });
}

function assertContained(
  directory: string,
  file: string,
  reference: string,
): void {
  const target = relative(directory, resolve(file, "..", reference));
  assert.ok(
    target !== ".." && !target.startsWith("../") && !isAbsolute(target),
    `${file}: ${reference}`,
  );
}

function assertLocalImports(
  directory: string,
  file: string,
  text: string,
): void {
  for (const specifier of specifiers(text)) {
    if (specifier.startsWith(".") || isAbsolute(specifier)) {
      assertContained(directory, file, specifier);
    }
  }
}

function assertPairReferencesRemainInside(paths: string[]): void {
  for (const path of paths) {
    const text = readFileSync(path, "utf8");
    assertLocalImports(pair, path, text);
    if (path.endsWith(".md")) {
      for (const link of localLinks(text)) assertContained(pair, path, link);
    }
  }
}

function workspaceDependencies(directory: string): string[] {
  const pkg = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));

  return Object.entries({ ...pkg.dependencies, ...pkg.devDependencies })
    .filter(([, value]) => String(value).startsWith("workspace:"))
    .map(([name]) => name)
    .sort();
}

test("workspace dependency ownership stays acyclic", () => {
  assert.deepEqual(
    specifiers(
      'import.meta\n  .resolve("owner/schema.json"); require.resolve("other");',
    ),
    ["owner/schema.json", "other"],
  );

  assert.deepEqual(workspaceDependencies(pair), []);
  assert.deepEqual(workspaceDependencies(workflow), [
    "@vulcancodehq/foreman-contract",
  ]);
  const pairFiles = files(pair);
  assert.deepEqual(
    pairFiles
      .filter((path) => /\.(?:[cm]?[jt]s|[jt]sx)$/i.test(path))
      .map((path) => relative(root, path)),
    [],
    "packages/pair must not contain legacy JS/TS runtime files",
  );
  assertPairReferencesRemainInside(pairFiles);
  for (const path of files(workflow).filter((path) =>
    /\.(mjs|ts|js)$/.test(path),
  )) {
    for (const specifier of specifiers(readFileSync(path, "utf8"))) {
      if (/^@vulcancodehq\/foreman-contract(?:\/|$)/.test(specifier)) {
        assert.ok(relative(workflow, path).startsWith("tests/"), path);
        continue;
      }
      assert.doesNotMatch(
        specifier,
        /(?:^|\/)(?:contract|crates|packages)\/|@vulcancodehq\/(?:foreman|pair)(?:\/|$)/,
        path,
      );
      const local = relative(workflow, path);
      if (
        (local.startsWith("skills/") || local.startsWith("scripts/")) &&
        (specifier.startsWith(".") || isAbsolute(specifier))
      ) {
        assertContained(workflow, path, specifier);
      }
    }
  }
  for (const path of files(join(root, "contract"))) {
    const text = readFileSync(path, "utf8");
    const internals = /(?:^|\/)(?:crates|scripts)\//;
    for (const specifier of specifiers(text))
      assert.doesNotMatch(specifier, internals, path);
    assert.doesNotMatch(text, /(?:\.\.\/)+(?:crates|scripts)\//, path);
    if (path.endsWith(".md"))
      assert.doesNotMatch(text, /\b(?:crates|scripts)\//, path);
  }
});

test("copied workflow skills stand alone", (t) => {
  const names = [
    "audit-comments",
    "assess-business-idea",
    "create-verification-recipe",
    "develop-product",
    "learn-from-failures",
    "plan-release",
    "publish-backlog",
    "shape-product",
  ];
  const embedded = mkdtempSync(join(tmpdir(), "workflow-embedded-"));

  t.after(() => rmSync(embedded, { recursive: true, force: true }));

  cpSync(join(workflow, "skills"), embedded, { recursive: true });
  embedStages(embedded);
  for (const name of names) {
    const isolated = mkdtempSync(join(tmpdir(), "workflow-copy-"));

    t.after(() => rmSync(isolated, { recursive: true, force: true }));

    const copied = join(isolated, "skills", name);
    cpSync(join(embedded, name), copied, { recursive: true });
    const check = spawnSync(
      process.execPath,
      [join(workflow, "scripts/check-skills.mjs"), isolated],
      { cwd: isolated, encoding: "utf8" },
    );
    assert.equal(check.status, 0, `${name}: ${check.stdout}${check.stderr}`);
    for (const path of files(copied)) {
      const text = readFileSync(path, "utf8");
      assert.doesNotMatch(
        text,
        /packages\/(?:workflow|pair)\b|vulcancodehq\/skills|\bcrates\//,
        path,
      );
      for (const [reference] of text.matchAll(/(?:\.\.\/)+scripts\//g)) {
        assertContained(copied, path, reference);
      }
      assertLocalImports(copied, path, text);
      assert.ok(!text.includes(root), path);
      if (["assess-business-idea", "shape-product"].includes(name)) {
        assert.ok(!path.endsWith(".mjs"), path);
        assert.doesNotMatch(text, /foreman/i, path);
      }
    }
  }
});
