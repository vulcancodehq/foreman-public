import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { join } from "node:path";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const directory = "skills/foreman-setup";
const skill = readRendered("foreman-setup");

const spans = (source = skill): string[] =>
  [...source.matchAll(/`([^`\n]+)`/g)].map((match) => match[1] ?? "");

test("setup skill is packaged with explicit invocation metadata", () => {
  const frontmatter = /^---\n([\s\S]*?)\n---\n/.exec(skill)?.[1];
  assert.ok(frontmatter);
  assert.match(frontmatter, /^name: foreman-setup$/m);
  assert.match(frontmatter, /^argument-hint: <owner\/repo> <checkout>$/m);
  assert.doesNotMatch(
    frontmatter,
    /^disable-model-invocation:|^allowed-tools:/m,
  );
  assert.match(
    readRendered("foreman-setup", "SKILL.md", "claude"),
    /\$ARGUMENTS/,
  );
  const agy = readRendered("foreman-setup", "SKILL.md", "agy");
  assert.match(agy, /`\/foreman-setup`/);
  assert.match(agy, /`write_file`/);
  assert.match(skill, /`\$foreman-setup`/);
  assert.ok(skill.split("\n").length < 500);
  const metadata = readFileSync(join(directory, "agents/openai.yaml"), "utf8");
  assert.match(metadata, /display_name: Foreman setup/);
  assert.match(metadata, /policy:\n  allow_implicit_invocation: false/);
  assert.ok(readdirSync("skills").includes("foreman-setup"));
});

test("setup uses shipped Rust Foreman commands and supported flags", () => {
  assert.equal(
    spans().find((span) => span.startsWith("foreman doctor ")),
    "foreman doctor --json",
  );
  for (const span of spans().filter((item) => item.startsWith("foreman "))) {
    assert.doesNotThrow(() => rustCliSpanFlags(span), span);
  }
  for (const command of [
    "doctor",
    "init",
    "ci-profile",
    "config",
    "lint",
    "issue-write",
  ])
    assert.ok(spans().some((span) => span.startsWith(`foreman ${command} `)));
});

test("setup restricts writes to CLI init and issue-write, and gh to reads", () => {
  for (const span of spans()) {
    if (
      span.startsWith("foreman ") &&
      /--body-file|--add-label|--set-label|--type|--milestone|--add-blocked-by|--add-sub-issue|--parent|--area/.test(
        span,
      )
    ) {
      assert.match(span, /^foreman (?:init|issue-write)\b/, span);
    }
    if (span.startsWith("gh "))
      assert.match(
        span,
        /^gh (?:issue view|issue list|pr view|label list)\b/,
        span,
      );
  }
  assert.doesNotMatch(
    skill,
    /`gh (?:issue (?:edit|create|close)|pr (?:create|merge|edit)|api)\b/,
  );
  assert.doesNotMatch(skill, /`git (?:commit|push)\b/);
  assert.doesNotMatch(
    skill,
    /`foreman (?:watch|launch|resume|rearm|disarm|verify|migrate)\b/,
  );
});
