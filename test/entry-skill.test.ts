import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { parse } from "yaml";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const skill = readRendered("foreman");
const guidance = readdirSync("skills/foreman/references")
  .filter((file) => file.endsWith(".md"))
  .map((file) => readRendered("foreman", `references/${file}`))
  .join("\n");
const spans = [...(skill + "\n" + guidance).matchAll(/`([^`\n]+)`/g)].map(
  (m) => m[1]!,
);

test("entry metadata and packaging support explicit use across supported hosts", () => {
  const frontmatter = parse(/^---\n([\s\S]*?)\n---/.exec(skill)![1]!);
  assert.equal(frontmatter.name, "foreman");
  assert.ok(frontmatter["argument-hint"]);
  const metadata = parse(
    readFileSync("skills/foreman/agents/openai.yaml", "utf8"),
  );
  assert.equal(metadata.interface.display_name, "Foreman");
  assert.ok(metadata.interface.short_description);
  assert.equal(metadata.policy.allow_implicit_invocation, false);
  const claudeRendered = readRendered("foreman", "SKILL.md", "claude");
  assert.match(claudeRendered, /\$ARGUMENTS/);
  assert.match(claudeRendered, /^disable-model-invocation: true$/m);
  const agyRendered = readRendered("foreman", "SKILL.md", "agy");
  assert.match(agyRendered, /Use `agy` for `<host>`/);
  assert.match(agyRendered, /`write_file`/);
  assert.match(skill, /`\$foreman`/);
  assert.ok(readdirSync("skills").includes("foreman"));
  assert.ok(existsSync("skills/foreman/SKILL.md"));
});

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
  }
});
