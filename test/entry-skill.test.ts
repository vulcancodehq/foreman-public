import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const skill = readRendered("foreman");
const guidance = readdirSync("skills/foreman/references")
  .filter((file) => file.endsWith(".md"))
  .map((file) => readRendered("foreman", `references/${file}`))
  .join("\n");
const spans = [...(skill + "\n" + guidance).matchAll(/`([^`\n]+)`/g)].map(
  (m) => m[1]!,
);

test("entry resolves context first and every command and option exists in Rust CLI", () => {
  assert.equal(
    spans.find((s) => s.startsWith("foreman ")),
    "foreman context --skill entry --args-file <args-file> --json",
  );
  const refinePrompt = readFileSync(
    "crates/foremand/src/refine_prompt.md",
    "utf8",
  );
  const promptSpans = [...refinePrompt.matchAll(/`([^`\n]+)`/g)].map(
    (match) => match[1]!,
  );
  for (const span of [...spans, ...promptSpans].filter((s) =>
    s.startsWith("foreman "),
  )) {
    assert.doesNotThrow(() => rustCliSpanFlags(span), span);
  }
});

test("all entry skills pass host-written argument files and leave grammar to context", () => {
  for (const [directory, id] of [
    ["foreman", "entry"],
    ["foreman-coordinator", "coordinator"],
    ["foreman-issue", "issue"],
    ["foreman-file", "file"],
    ["foreman-investigate", "investigate"],
    ["foreman-schedule", "schedule"],
    ["foreman-setup", "setup"],
  ]) {
    const source = readRendered(directory!);
    assert.ok(
      source.includes(
        `foreman context --skill ${id} --args-file <args-file> --json`,
      ),
    );
    assert.doesNotMatch(
      source,
      /foreman context[^\n]*<<|FOREMAN_ARGS|\$ARGUMENTS\n/,
    );
    for (const [, span = ""] of source.matchAll(/`(foreman [^`\n]+)`/g))
      assert.doesNotThrow(
        () => rustCliSpanFlags(span),
        `${directory}: ${span}`,
      );
  }
});
