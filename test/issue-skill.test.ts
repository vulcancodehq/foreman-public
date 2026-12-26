import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const skill = readRendered("foreman-issue");

const spans = (source = skill): string[] =>
  [...source.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]!);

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
