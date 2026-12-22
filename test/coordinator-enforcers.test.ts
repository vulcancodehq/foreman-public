import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import {
  renderSkill,
  rustCliCommands,
  rustCommandFields,
  rustLintRuleIds,
  rustTestNames,
} from "./support/rust-inventory.ts";

const directory = "skills/foreman-coordinator";
const inventory = "references/enforcers.md";
const prohibition = /\b(?:never|do not|must not|may not|cannot|don't)\b/i;

const normalize = (text: string): string => text.replace(/\s+/g, " ").trim();

function markdownFiles(directory: string): string[] {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = join(directory, entry.name);

    return entry.isDirectory()
      ? markdownFiles(path)
      : /\.(?:md|mdx|markdown)$/i.test(entry.name)
        ? [path]
        : [];
  });
}

function paragraphSentences(text: string): string[] {
  const source = normalize(text);
  const masked = source.replace(/(`+)([\s\S]*?)\1/g, (code) =>
    "x".repeat(code.length),
  );
  const result: string[] = [];
  let start = 0;
  for (const match of masked.matchAll(/[.!?](?=\s|$)/g)) {
    result.push(source.slice(start, match.index + 1).trim());
    start = match.index + 1;
  }
  result.push(source.slice(start).trim());

  return result.filter((sentence) => prohibition.test(sentence));
}

function sentences(text: string): string[] {
  return text
    .split(/\n\s*\n/)
    .flatMap((paragraph) =>
      paragraph.trim().startsWith("|")
        ? paragraph
            .split("\n")
            .flatMap((line) =>
              line.split(/(?<!\\)\|/).flatMap(paragraphSentences),
            )
        : paragraphSentences(paragraph),
    );
}

interface Row {
  rule: string;
  enforcer: string;
}

function rows(table: string): Row[] {
  return table
    .split("\n")
    .filter(
      (line) => line.startsWith("| ") && !/^\| (?:Rule|[-:]+)\s*\|/.test(line),
    )
    .map((line) => {
      const cells = line
        .split(/(?<!\\)\|/)
        .slice(1, -1)
        .map((cell) => normalize(cell.replace(/\\\|/g, "|")));
      assert.equal(
        cells.length,
        2,
        `expected Rule and Enforcer cells: ${line}`,
      );

      return { rule: cells[0]!, enforcer: cells[1]! };
    });
}

const commands = rustCliCommands();
const lintRules = rustLintRuleIds();
const rustTests = rustTestNames();

function resolves(enforcer: string): boolean {
  if (/^pending: #(?:579|583|585|587|588)$/.test(enforcer)) return false;
  if (
    enforcer === "judgement" ||
    enforcer === "unenforced" ||
    /^pending: #[1-9]\d*$/.test(enforcer)
  )
    return true;
  const lint = /^lint: ([\w-]+)$/.exec(enforcer);
  if (lint?.[1]) return lintRules.has(lint[1]);
  const command = /^(command|field): foreman ([a-z][a-z-]*)(.*)$/.exec(
    enforcer,
  );
  if (!command) return false;
  const [, kind, name, suffix] = command;
  if (!name || !commands.has(name)) return false;
  if (kind === "command") {
    const fnName = /^; test: ([a-zA-Z_][a-zA-Z0-9_]*)$/.exec(suffix ?? "")?.[1];

    return fnName !== undefined && rustTests.has(fnName);
  }
  const field = /^ ([a-zA-Z_][\w]*)$/.exec(suffix ?? "")?.[1];

  return field !== undefined && rustCommandFields(name).has(field);
}

function validate(sources: string[], table: string): string[] {
  const rules = rows(table);
  const allSentences = sources.flatMap(sentences);
  const normalized = sources.map(normalize);
  const findings: string[] = [];
  for (const sentence of allSentences) {
    if (!rules.some((row) => row.rule && sentence.includes(row.rule)))
      findings.push(`unclassified prohibition: ${sentence}`);
  }
  for (const row of rules) {
    if (!prohibition.test(row.rule))
      findings.push(`not a prohibition clause: ${row.rule}`);
    if (!row.rule || !normalized.some((source) => source.includes(row.rule)))
      findings.push(`stale rule: ${row.rule}`);
    if (!resolves(row.enforcer))
      findings.push(`unresolved enforcer: ${row.enforcer}`);
  }

  return findings;
}

const table = (rule: string, enforcer = "judgement"): string =>
  `| Rule | Enforcer |\n| --- | --- |\n| ${rule} | ${enforcer} |`;

test("every coordinator prohibition has a current, resolvable classification", () => {
  const files = new Map(
    markdownFiles(directory).map((path) => [
      path.slice(directory.length + 1),
      readFileSync(path, "utf8"),
    ]),
  );
  for (const host of ["claude", "codex", "agy"] as const) {
    const rendered = renderSkill(files, host);
    const sources = [...rendered]
      .filter(([path]) => path !== inventory)
      .map(([, text]) => text);
    assert.deepEqual(validate(sources, rendered.get(inventory)!), [], host);
  }
});

test("unclassified prohibitions fail in the core and event references", () => {
  for (const phrase of [
    "Never",
    "Do not",
    "Must not",
    "May not",
    "Cannot",
    "Don't",
    "NEVER",
  ]) {
    const source = `${phrase} disclose private data.`;
    assert.match(
      validate(["Core.", source], table("Never retry."))[0]!,
      /unclassified prohibition/,
    );
  }
  assert.equal(
    sentences("Read `file.md`. Do not write it. Never retry.").length,
    2,
  );
  assert.equal(sentences("Do not\nwrite it.").length, 1);
});

test("removed and reworded rules leave stale inventory entries", () => {
  assert.deepEqual(
    validate(
      ["Never write private data."],
      table("Never disclose private data."),
    ),
    [
      "unclassified prohibition: Never write private data.",
      "stale rule: Never disclose private data.",
    ],
  );
});

test("enforcers resolve public Rust CLI identifiers, lint rules and behavioural tests", () => {
  for (const enforcer of [
    "judgement",
    "pending: #589",
    "unenforced",
    "lint: section-missing",
    "field: foreman context repo",
    "field: foreman context args_raw",
    "field: foreman bootstrap event_cursor",
    "field: foreman plan outside_goal",
    "field: foreman reconcile guide",
    "field: foreman reconcile command",
    "field: foreman refine next",
    "field: foreman refine disposition",
    "field: foreman run-diagnostic seed_reused",
    "command: foreman issue-write; test: issue_write_lifecycle_dry_run_url_encoding_conflict_and_unconfigured_writer",
  ])
    assert.ok(resolves(enforcer), enforcer);
  for (const enforcer of [
    "",
    "pending: #0",
    "pending: #579",
    "pending: #583",
    "pending: #585",
    "pending: #587",
    "pending: #588",
    "pending: later",
    "lint: absent-rule",
    "scenario: coordinator-investigation",
    "field: foreman context absent_field",
    "field: foreman context defaultBranch",
    "field: foreman absent repo",
    "command: foreman absent; test: anything",
    "command: foreman issue-write; test: absent_refusal",
    "command: foreman watch-service; test: anything",
    "test/skill.test.ts",
    "regex: Never disclose",
  ])
    assert.equal(resolves(enforcer), false, enforcer);
  assert.match(
    validate(
      ["Never disclose."],
      table("Never disclose.", "lint: absent-rule"),
    )[0]!,
    /unresolved enforcer/,
  );
});
