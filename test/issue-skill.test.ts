import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { join } from "node:path";
import { parse } from "yaml";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const directory = "skills/foreman-issue";
const skill = readRendered("foreman-issue");

const spans = (source = skill): string[] =>
  [...source.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]!);

test("issue skill is packaged for explicit founder invocation", () => {
  const frontmatter = /^---\n([\s\S]*?)\n---\n/.exec(skill)?.[1];
  assert.ok(frontmatter);
  assert.match(frontmatter, /^name: foreman-issue$/m);
  assert.equal(
    parse(frontmatter)["argument-hint"],
    "[--repo <owner/repo>] [--checkout <path>]",
  );
  assert.doesNotMatch(
    frontmatter,
    /^disable-model-invocation:|^allowed-tools:/m,
  );
  const claude = readRendered("foreman-issue", "SKILL.md", "claude");
  assert.match(claude, /\$ARGUMENTS/);
  assert.match(claude, /^disable-model-invocation: true$/m);
  const agy = readRendered("foreman-issue", "SKILL.md", "agy");
  assert.match(agy, /`\/foreman-issue`/);
  assert.match(agy, /`write_file`/);
  assert.ok(skill.split("\n").length < 500);
  const metadata = readFileSync(join(directory, "agents/openai.yaml"), "utf8");
  assert.match(metadata, /display_name: "?Foreman issue"?/);
  assert.match(metadata, /short_description: [^\n]+/);
  assert.match(metadata, /policy:\n  allow_implicit_invocation: false/);
  assert.ok(readdirSync("skills").includes("foreman-issue"));
  assert.ok(existsSync(join(directory, "SKILL.md")));
});

test("issue skill resolves context before repository reads", () => {
  assert.equal(
    spans().find((span) => span.startsWith("foreman ")),
    "foreman context --skill issue --args-file <args-file> --json",
  );
  assert.ok(
    spans().includes(
      "gh repo view <repo> --json defaultBranchRef --jq .defaultBranchRef.name",
    ),
  );
  assert.ok(spans().includes("git show origin/<default>:.github/foreman.yml"));
  assert.ok(
    skill.indexOf("gh issue list --repo <repo> --state open --search") >
      skill.indexOf("git -C <checkout> fetch origin"),
  );
});

test("all prescribed foreman commands and flags ship in Rust CLI", () => {
  const allowed = new Set(["context", "issue-write", "lint", "authority"]);
  const seen = new Set<string>();
  for (const span of spans().filter((item) => item.startsWith("foreman "))) {
    const { command } = rustCliSpanFlags(span);
    assert.ok(allowed.has(command), span);
    seen.add(command);
  }
  assert.deepEqual([...seen].sort(), [...allowed].sort());
});

test("issue create and repair commands pair dry runs with applies", () => {
  const calls = spans();
  const creates = calls.filter((span) =>
    span.startsWith("foreman issue-write <repo> --create "),
  );
  assert.equal(creates.length, 2);
  assert.ok(creates[0]!.includes("--dry-run"));
  assert.equal(creates[1], creates[0]!.replace(" --dry-run", ""));
  for (const flag of [
    "--basis founder-request",
    "--title",
    "--type",
    "--label 'area: <area>'",
    "--label 'priority: <priority>'",
    "--label 'spec: draft'",
    "[--milestone '<milestone>']",
    "[--blocked-by <n|owner/repo#n>]",
    "[--parent <n>]",
    "--body-file -",
  ])
    assert.ok(creates[0]!.includes(flag), flag);
  for (const field of [
    "--add-blocked-by <n|owner/repo#n>",
    "--body-file -",
    "--set-label '<label>' --type <type> --milestone '<milestone>'",
  ]) {
    const dry = calls.find(
      (span) =>
        span.startsWith(`foreman issue-write <repo> <new> ${field}`) &&
        span.includes("--dry-run"),
    );
    assert.ok(dry, field);
    assert.ok(calls.includes(dry.replace(" --dry-run", "")), field);
  }
});

test("issue drafting names required sections and uses the new issue identifier", () => {
  for (const section of [
    "## Goal",
    "## Done when",
    "## Out of scope",
    "## Choices made",
  ])
    assert.ok(spans().includes(section));
  assert.ok(
    spans().includes(
      "gh issue view <new> --repo <repo> --json body,labels,milestone,issueType,blockedBy,parent --jq .",
    ),
  );
  for (const span of spans().filter(
    (item) => item.includes("--label") || item.includes("--set-label"),
  ))
    assert.ok(!span.includes("spec: ready"), span);
});

test("GitHub is read-only and git reads retain the sandbox-safe shapes", () => {
  for (const span of spans().filter((item) => item.startsWith("gh ")))
    assert.match(
      span,
      /^gh (?:issue view|issue list|repo view|label list|api repos\/<repo>\/contents\/\.github\/foreman\.yml -H)\b/,
      span,
    );
  assert.doesNotMatch(
    skill,
    /\bgh (?:issue (?:create|edit|comment|close)|pr)\b/,
  );
  assert.doesNotMatch(
    skill,
    /\bgit (?:commit|push|checkout|switch|branch|worktree|reset|add)\b/,
  );
  for (const command of [
    "git show <sha>:<path>",
    "git show <sha>:<dir>",
    "git show <sha>:",
    "git grep -F <pattern> <sha> -- <paths>",
    "git log --oneline -n 20",
  ])
    assert.ok(spans().includes(command), command);
  assert.deepEqual(
    spans().filter((span) => span.startsWith("git -C ")),
    ["git -C <checkout> fetch origin"],
  );
});
