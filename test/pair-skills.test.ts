import assert from "node:assert/strict";
import { globSync, readFileSync } from "node:fs";
import { test } from "node:test";
import {
  pairCliSpanFlags,
  pairCliTree,
  rustCliSpanFlags,
} from "./support/rust-inventory.ts";

const pairMarkdownFiles = [
  ...globSync("packages/pair/skills/**/*.md"),
  ...globSync("packages/pair/hosts/claude/commands/*.md"),
  ...globSync("packages/pair/hosts/codex/skills/*/SKILL.md"),
  ...globSync("packages/pair/hosts/agy/skills/*/SKILL.md"),
  "packages/pair/hosts/claude/README.md",
].sort();

function commandSpans(text: string): string[] {
  const spans: string[] = [];
  for (const match of text.matchAll(/`([^`\n]+)`/g)) {
    if (match[1]) spans.push(match[1]);
  }
  for (const fence of text.matchAll(/```sh\n([\s\S]*?)```/g)) {
    for (const line of (fence[1] ?? "").split("\n")) {
      const trimmed = line.trim();
      if (trimmed && !trimmed.startsWith("#")) spans.push(trimmed);
    }
  }

  return spans;
}

const VALID_SPANS = [
  "pair config --json",
  "pair config --json show",
  "pair config --cwd /tmp show",
  "pair config show --cwd /tmp --config /tmp/c.json --json",
  "pair qa-scenario validate scenario.json --json",
  "pair qa-mockup render mockup.html --recipe dir#check --width 1280 --height 720 --out out.png --playwright /pw --json",
];

const INVALID_SPANS = [
  "pair review --pr 1 --background",
  "pair review --pr 1 --reviewer-model opus",
  "pair review --base_ref main",
  "pair review --PR 1",
  "pair land --pr 1 --qa-timeout 60",
  "pair merge-plan --pr 1 --hand-back",
  "pair config bogus",
  "pair config --json bogus",
  "pair config --cwd /tmp bogus",
  "pair config [bogus]",
  "pair qa-scenario bogus",
  "pair qa-mockup bogus",
  "pair bogus",
];

const EXPECTED_PAIR_COMMANDS = [
  "attribution",
  "cancel",
  "comment-check",
  "config",
  "discuss",
  "land",
  "merge-plan",
  "ping",
  "push",
  "qa-assess",
  "qa-gate",
  "qa-mockup",
  "qa-ping",
  "qa-publish",
  "qa-scenario",
  "respond",
  "result",
  "review",
  "status",
  "status-qa",
  "wait",
  "wait-checks",
];

test("every pair and foreman command span in Pair skills and host wrappers matches Rust CLIs", () => {
  assert.ok(pairMarkdownFiles.length >= 15);
  let checkedPair = 0;
  let checkedForeman = 0;
  for (const file of pairMarkdownFiles) {
    const text = readFileSync(file, "utf8");
    for (const span of commandSpans(text)) {
      if (span.startsWith("pair ")) {
        checkedPair++;
        assert.doesNotThrow(() => pairCliSpanFlags(span), `${file}: ${span}`);
      } else if (span.startsWith("foreman ")) {
        checkedForeman++;
        assert.doesNotThrow(() => rustCliSpanFlags(span), `${file}: ${span}`);
      }
    }
  }
  assert.ok(checkedPair >= 25, `expected >=25 pair spans, got ${checkedPair}`);
  assert.ok(
    checkedForeman >= 2,
    `expected >=2 foreman spans, got ${checkedForeman}`,
  );
  for (const valid of VALID_SPANS)
    assert.doesNotThrow(() => pairCliSpanFlags(valid), valid);
  for (const invalid of INVALID_SPANS)
    assert.throws(() => pairCliSpanFlags(invalid), invalid);
  assert.deepEqual(
    [...pairCliTree().subcommands.keys()].sort(),
    EXPECTED_PAIR_COMMANDS,
  );
});

test("Pair skills and host wrappers drop legacy mjs runners and adopt decoupled park-armed and build slots", () => {
  for (const file of pairMarkdownFiles) {
    const text = readFileSync(file, "utf8");
    for (const legacy of [
      "pair.mjs",
      "push.mjs",
      "comment-check.mjs",
      "qa-mockup.mjs",
      "qa-scenario.mjs",
      "CLAUDE_PLUGIN_ROOT}/bin",
      "../../bin/",
    ])
      assert.ok(!text.includes(legacy), `${file}: legacy reference ${legacy}`);
  }
  for (const file of [
    "packages/pair/skills/implement/SKILL.md",
    "packages/pair/skills/implement/references/review-loop.md",
    "packages/pair/skills/land/SKILL.md",
  ]) {
    const text = readFileSync(file, "utf8");
    assert.ok(
      text.includes("pair land --park-armed"),
      `${file}: missing decoupled park-armed exit`,
    );
  }
  for (const file of [
    "packages/pair/skills/implement/SKILL.md",
    "packages/pair/skills/implement/references/review-loop.md",
  ]) {
    const text = readFileSync(file, "utf8");
    assert.ok(
      text.includes("foreman exec --slot build --wait-timeout-ms 600000 --"),
      `${file}: missing build-slot governance command`,
    );
  }
  for (const file of [
    "packages/pair/hosts/claude/commands/config.md",
    "packages/pair/hosts/codex/skills/config/SKILL.md",
    "packages/pair/hosts/agy/skills/config/SKILL.md",
  ]) {
    assert.ok(
      readFileSync(file, "utf8").includes("pair config show"),
      `${file}: missing native pair config show`,
    );
  }
});
