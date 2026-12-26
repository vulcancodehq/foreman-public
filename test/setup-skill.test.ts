import { readRendered } from "./support/skill-text.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";

const skill = readRendered("foreman-setup");

const spans = (source = skill): string[] =>
  [...source.matchAll(/`([^`\n]+)`/g)].map((match) => match[1] ?? "");

test("setup uses shipped Rust Foreman commands and supported flags", () => {
  for (const span of spans().filter((item) => item.startsWith("foreman "))) {
    assert.doesNotThrow(() => rustCliSpanFlags(span), span);
  }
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
