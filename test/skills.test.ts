import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { parse } from "yaml";
import { rustCliSpanFlags } from "./support/rust-inventory.ts";
import { readRendered } from "./support/skill-text.ts";

test("packaged investigation metadata supports explicit invocation across supported hosts", () => {
  const skill = readRendered("foreman-investigate");
  const frontmatter = parse(/^---\n([\s\S]*?)\n---/.exec(skill)![1]!);
  assert.equal(frontmatter.name, "foreman-investigate");
  assert.equal(
    frontmatter["argument-hint"],
    "[--repo <owner/repo>] [--checkout <path>] [--issue <n>] [--question Q<n>] [--commit <sha>] <question>",
  );
  const claude = readRendered("foreman-investigate", "SKILL.md", "claude");
  assert.match(claude, /^disable-model-invocation: true$/m);
  const agy = readRendered("foreman-investigate", "SKILL.md", "agy");
  assert.match(agy, /`\/foreman-investigate`/);
  assert.match(agy, /`write_file`/);
  const metadata = parse(
    readFileSync("skills/foreman-investigate/agents/openai.yaml", "utf8"),
  );
  assert.equal(metadata.policy.allow_implicit_invocation, false);
  assert.ok(readdirSync("skills").includes("foreman-investigate"));
  assert.ok(existsSync("skills/foreman-investigate/SKILL.md"));
});

test("investigation command examples use supported Rust CLI flags and read-only GitHub operations", () => {
  const skill = readRendered("foreman-investigate");
  const spans = [...skill.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]!);
  assert.equal(
    spans.find((span) => span.startsWith("foreman ")),
    "foreman context --skill investigate --args-file <args-file> --json",
  );
  assert.ok(
    spans
      .find((span) => span.startsWith("foreman run-diagnostic"))!
      .includes("--ref <sha> --json -- <argv>..."),
  );
  for (const span of spans.filter((span) => span.startsWith("foreman "))) {
    assert.doesNotThrow(() => rustCliSpanFlags(span), span);
  }
  for (const span of spans.filter((span) => span.startsWith("gh ")))
    assert.match(
      span,
      /^gh (?:issue view|pr view|repo view|api repos\/<repo>\/commits\/<(?:default|commit)>)/,
    );
});
