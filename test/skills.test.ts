import assert from "node:assert/strict";
import { test } from "node:test";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";
import { readRendered } from "./support/skill-text.ts";

test("investigation command examples use supported Rust CLI flags and read-only GitHub operations", () => {
  const skill = readRendered("foreman-investigate");
  const spans = [...skill.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]!);
  for (const span of spans.filter((span) => span.startsWith("foreman "))) {
    assert.doesNotThrow(() => rustCliSpanFlags(span), span);
  }
  for (const span of spans.filter((span) => span.startsWith("gh ")))
    assert.match(
      span,
      /^gh (?:issue view|pr view|repo view|api repos\/<repo>\/commits\/<(?:default|commit)>)/,
    );
});
