import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, extname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import {
  extractCliSegmentsFromMarkdown,
  validateDocCliSegment,
} from "./support/doc-cli.ts";
import { locateMarkdownSection } from "./support/rust-inventory.ts";

const root = fileURLToPath(new URL("../", import.meta.url));
const docs = readdirSync(resolve(root, "docs"), {
  recursive: true,
  encoding: "utf8",
})
  .filter((path) => path.endsWith(".md"))
  .map((path) => `docs/${path}`);

function linkTargets(text: string): string[] {
  let fence: { character: string; length: number } | undefined;
  const prose = text
    .split("\n")
    .filter((line) => {
      const marker = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
      if (fence) {
        if (
          marker &&
          marker[1]![0] === fence.character &&
          marker[1]!.length >= fence.length &&
          marker[2]!.trim() === ""
        )
          fence = undefined;

        return false;
      }
      if (marker) {
        fence = { character: marker[1]![0]!, length: marker[1]!.length };

        return false;
      }

      return true;
    })
    .join("\n")
    .replace(/(`+)[\s\S]*?\1/g, "");
  const targets = [
    ...prose.matchAll(
      /!?\[[^\]\n]*\]\(\s*(<[^>\n]*>|[^\s)]+)(?:\s+["'][^\n]*?["'])?\s*\)/g,
    ),
    ...prose.matchAll(/^ {0,3}\[[^\]\n]+\]:\s*(<[^>\n]*>|\S+)/gm),
  ];

  return targets.map((match) => match[1]!.replace(/^<|>$/g, ""));
}

test("README stays within 250 newline-terminated lines", () => {
  const lines =
    readFileSync(resolve(root, "README.md"), "utf8").match(/\n/g)?.length ?? 0;
  assert.ok(lines <= 250, `README has ${lines} lines; maximum is 250`);
});

for (const file of ["README.md", "AGENTS.md", ...docs]) {
  test(`${file} relative links resolve to files and valid fragment targets`, () => {
    for (const target of linkTargets(
      readFileSync(resolve(root, file), "utf8"),
    )) {
      if (/^[a-z][a-z\d+.-]*:/i.test(target)) continue;
      const label = `${file}: ${target}`;
      assert.ok(!target.startsWith("/"), `absolute link: ${label}`);
      const hash = target.indexOf("#");
      const path = decodeURIComponent(
        hash < 0 ? target : target.slice(0, hash),
      );
      const destination = resolve(dirname(resolve(root, file)), path || ".");
      const resolved = path ? destination : resolve(root, file);
      assert.ok(existsSync(resolved), `missing target: ${label}`);
      if (hash < 0) continue;
      const fragment = decodeURIComponent(target.slice(hash + 1));
      if (extname(resolved) === ".json") {
        assert.ok(
          statSync(resolved).isFile(),
          `fragment needs a file: ${label}`,
        );
        assert.ok(fragment.startsWith("/"), `expected JSON pointer: ${label}`);
        let value: unknown = JSON.parse(readFileSync(resolved, "utf8"));
        for (const token of fragment.slice(1).split("/")) {
          const key = token.replaceAll("~1", "/").replaceAll("~0", "~");
          assert.ok(
            value !== null &&
              typeof value === "object" &&
              Object.hasOwn(value, key),
            `missing JSON pointer target: ${label}`,
          );
          value = (value as Record<string, unknown>)[key];
        }
        continue;
      }
      assert.ok(
        statSync(resolved).isFile() && extname(resolved) === ".md",
        `anchor needs a Markdown file: ${label}`,
      );
      assert.equal(
        locateMarkdownSection(
          readFileSync(resolved, "utf8"),
          decodeURIComponent(target.slice(hash + 1)),
        ),
        "found",
        `missing or ambiguous heading: ${label}`,
      );
    }
  });
}

test("documentation index links every documentation page", () => {
  const targets = linkTargets(
    readFileSync(resolve(root, "docs/README.md"), "utf8"),
  ).map((target) => resolve(root, "docs", target.split("#")[0]!));
  for (const file of docs.filter((file) => file !== "docs/README.md"))
    assert.ok(
      targets.includes(resolve(root, file)),
      `documentation index omits ${file}`,
    );
});

test("command reference schema fields exist in contract schemas", () => {
  const commands = readFileSync(resolve(root, "docs/commands.md"), "utf8");
  const schemas = readdirSync(resolve(root, "contract/schema")).map((file) =>
    JSON.parse(readFileSync(resolve(root, "contract/schema", file), "utf8")),
  );
  const names = new Set<string>();

  function collect(value: unknown): void {
    if (!value || typeof value !== "object") return;
    const node = value as Record<string, unknown>;
    if (node.properties)
      for (const key of Object.keys(node.properties)) names.add(key);
    if (Array.isArray(node.enum))
      for (const value of node.enum)
        if (typeof value === "string") names.add(value);
    for (const child of Object.values(node)) collect(child);
  }

  for (const schema of schemas) collect(schema);
  for (const name of [
    "host_limit",
    "host_failures",
    "usage_limit",
    "evidence.host_failure.reset_at",
    "evidence.base_failure",
  ]) {
    assert.ok(commands.includes(name), name);
    for (const segment of name.split("."))
      assert.ok(names.has(segment), segment);
  }
});

test("the contract documents the exact closed cause set", () => {
  const contract = readFileSync(resolve(root, "contract/CONTRACT.md"), "utf8")
    .split("## 7. Pull requests")[1]!
    .split("## 8.")[0]!;
  assert.deepEqual(
    [...contract.matchAll(/^- `([a-z_]+)`:/gm)].map((match) => match[1]),
    [
      "base_failure",
      "lane_load",
      "missing_environment",
      "spec_gap",
      "review_finding",
      "founder_step",
      "host_failure",
      "other",
    ],
  );
});

test("doc CLI validator rejects unknown root flags, short flags, chains, and trailing flags", () => {
  for (const bad of [
    "foreman --bogus",
    "foreman -x",
    "foreman --json bogus",
    "foreman run-diagnostic owner/repo (--command cmd | -- <ARGV>...) --bogus",
    "pair --bogus",
    "pair -x",
    "pair config models",
  ]) {
    assert.throws(() => validateDocCliSegment(bad), bad);
  }
  const chained = extractCliSegmentsFromMarkdown(
    "`foreman status --json && foreman bogus`\n\n```sh\nforeman status --json | foreman bogus\n```",
  );
  assert.equal(chained.length, 4);
  assert.throws(() => chained.forEach(validateDocCliSegment));
  for (const snippet of [
    "`foreman refine <REPO> <ISSUE> --apply <FILE|-> --bogus`",
    "`foreman design <REPO> <ISSUE> [--file | --bogus]`",
  ]) {
    const segments = extractCliSegmentsFromMarkdown(snippet);
    assert.equal(segments.length, 1, snippet);
    assert.throws(() => validateDocCliSegment(segments[0] ?? ""), snippet);
  }
});

test("live documentation foreman and pair CLI spans exist in Rust CLIs", () => {
  const files = [
    "README.md",
    ...docs.filter((file) => !file.startsWith("docs/design/")),
  ];
  for (const file of files) {
    const text = readFileSync(resolve(root, file), "utf8");
    for (const segment of extractCliSegmentsFromMarkdown(text)) {
      assert.doesNotThrow(
        () => validateDocCliSegment(segment),
        `${file}: ${segment}`,
      );
    }
  }
});
