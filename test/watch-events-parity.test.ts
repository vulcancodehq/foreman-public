import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import schema from "../contract/schema/watch-event.schema.json" with { type: "json" };
import examples from "../contract/examples/output-formats.json" with { type: "json" };

import { findBlock, toRustCase } from "./support/rust-cli-tree.ts";
import { rustWatchEventTypes } from "./support/rust-inventory.ts";
import { coordinatorFiles, readSkill } from "./support/skill-text.ts";
import { watchEventEmitters } from "./support/watch-event-emitters.ts";

function read(path: string): string {
  return readFileSync(path, "utf8");
}

function* rustFiles(dir: string): Generator<[string, string]> {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (/^(tests|test_support)(\.rs)?$/.test(entry.name)) continue;
    const path = join(dir, entry.name);
    if (entry.isDirectory()) yield* rustFiles(path);
    else if (entry.name.endsWith(".rs")) yield [path, read(path)];
  }
}

function documentedWatchEvents(docs: string): string[] {
  const name = "`[a-z][a-z0-9]*(?:_[a-z0-9]+)*`";
  const declaration = new RegExp(
    `^\\s*(?:\\|\\s*(${name})\\s*\\||#{1,6}\\s+(${name})(?=\\s|:|$))`,
  );
  const on = "On (?:an? [a-z]+ )?";
  const separator = "(?:,\\s*(?:(?:and|or)\\s+)?|\\s+(?:and|or)\\s+)";
  const clause = new RegExp(
    `(?:^(?:${on})?|[.!?]\\s+${on})(${name}(?:${separator}${name})*)`,
    "g",
  );
  const event = new RegExp(name, "g");
  const declared = new Set<string>();
  for (const line of docs.split(/\r?\n/)) {
    const [, row, heading] = declaration.exec(line) ?? [];
    const lead = row ?? heading;
    if (lead) declared.add(lead.slice(1, -1));
    const bullet = /^\s*[-*+]\s+(.+)$/.exec(line)?.[1];
    if (!bullet) continue;
    for (const [, subjects = ""] of bullet.matchAll(clause)) {
      for (const [subject] of subjects.matchAll(event))
        declared.add(subject.slice(1, -1));
    }
  }

  return [...declared].sort();
}

const cfgEmitters = [
  '#[cfg(test)] #[path = "fixtures.rs"] pub(crate) mod fixtures;',
  "#[cfg(test)] mod probes;",
  '#[cfg(all(test, target_os = "macos"))]',
  "fn mac_probe() { send(WatchEvent::VisualQaHeld { reason }); }",
  "#[cfg(\n test \n)]",
  "fn multiline_probe() { send(WatchEvent::VisualQaStarted { pr }); }",
  '#[cfg(any(target_os = "linux", test, feature = "probe"))]',
  "fn either_probe() { send(WatchEvent::PrCheckHeld { pr }); }",
  '#[cfg(feature = "test-support")]',
  "fn supported_probe() { send(WatchEvent::PrCheckStarted { pr }); }",
  '#[cfg(not(any(test, feature = "test-support")))]',
  "fn production() { send(WatchEvent::Custom(payload)); }",
];

test("emitter inventory excludes Rust patterns, comparisons, imports, and test-only modules", () => {
  const { watch, attention } = watchEventEmitters([
    [
      "src/lib.rs",
      [
        ...cfgEmitters,
        "use WatchEvent::PrOpened;",
        "use PrAttentionReason::Conflicting;",
        "match event { WatchEvent::LaneExited { issue: i, repo, exit, ts_unix, attempt_id, outcome, pr } => f(i) }",
        "if let WatchEvent::PrMerged { pr_number: n, .. } = event { f(n); }",
        "while let Some(WatchEvent::PrBaseChanged { repo: name, base_ref, pr_number, ts_unix }) = v { f(name); }",
        "matches!(event, WatchEvent::PrClosed { head_sha: sha, .. });",
        "match reason { PrAttentionReason::ReviewStalled => f(), _ => {} }",
        "if reason == PrAttentionReason::ReviewRoundsExceeded {}",
        "if Some(PrAttentionReason::RequiredCheckMissing) != record.reason {}",
        "let label = PrAttentionReason::ReviewBlocked.as_str();",
        "let found = reasons.contains(&PrAttentionReason::CleanDisarmed);",
        'let label = format!("{:?}", PrAttentionReason::Conflicting);',
        "match outcome { A => if ready { report() } else { send(WatchEvent::Paused { scope }); }",
        "WatchEvent::HealthChanged { evidence } => f(evidence), _ => {} }",
        "let event = WatchEvent::GateCleared { repo, issue, gate: name, ts_unix };",
        "send(WatchEvent::PrAttentionChanged { reason: Some(PrAttentionReason::Disarmed,) });",
        "let observation = Attention { reason: PrAttentionReason::ReviewStalled, evidence };",
        "impl From<PrAttention> for Attention { fn from(record: PrAttention) -> Self {",
        "let reason = match record.detail { Detail::Rounds => { evidence = build(); PrAttentionReason::ReviewRoundsExceeded }",
        "Detail::Checks => PrAttentionReason::RequiredCheckMissing, }; Self { reason, evidence } } }",
      ].join("\n"),
    ],
    [
      "src/fixtures.rs",
      "fn sample() { send(WatchEvent::RateLimitAlert { resource, remaining, reset_unix, ts_unix }); }",
    ],
    ["src/probes/mod.rs", "mod fixtures;"],
    [
      "src/probes/fixtures.rs",
      "fn sample() { send(WatchEvent::BecameReady { repo, issue, ts_unix }); }",
    ],
  ]);
  assert.deepEqual([...watch].sort(), [
    "custom",
    "gate_cleared",
    "paused",
    "pr_attention_changed",
  ]);
  assert.deepEqual([...attention].sort(), [
    "disarmed",
    "required-check-missing",
    "review-rounds-exceeded",
    "review-stalled",
  ]);
});

test("the watch event inventory reads top-level struct, tuple, and unit variants", () => {
  assert.deepEqual(
    rustWatchEventTypes(`pub enum WatchEvent {
      StructEvent { value: Nested<Other> },
      #[doc = "A tuple containing nested types."]
      TupleEvent
      (
        Vec<(Foo, Bar)>,
      ),
      MultilineStruct
      { value: u64 },
      UnitEvent
    }`),
    ["struct_event", "tuple_event", "multiline_struct", "unit_event"],
  );
});

test("coordinator actions inventory event declarations in both directions", () => {
  const docs = [
    "| `stale_event` | See `pr_opened` for further context. |",
    "- On `pr_closed` or `pr_behind`, refresh PR evidence. On `checks_passed`, wake.",
    "- Read about `pr_merged` before updating.",
    "### `paused`",
  ].join("\n");
  assert.deepEqual(documentedWatchEvents(docs), [
    "checks_passed",
    "paused",
    "pr_behind",
    "pr_closed",
    "stale_event",
  ]);
});

test("watch events agree across Rust, schema, production emitters, and coordinator actions", () => {
  const rust = rustWatchEventTypes().sort();
  assert.deepEqual(
    schema.oneOf.map((branch) => branch.properties.type.const).sort(),
    rust,
  );
  for (const branch of schema.oneOf) {
    assert.equal(branch.additionalProperties, false);
    assert.ok(
      branch.required.includes("type") && branch.required.includes("ts_unix"),
    );
  }

  const reasonEnum = findBlock(
    read("crates/foreman-protocol/src/types.rs"),
    /pub enum PrAttentionReason\s*\{/,
  );
  assert.ok(reasonEnum, "missing PrAttentionReason");
  const reasons = [...reasonEnum.matchAll(/^\s*([A-Z]\w*),/gm)]
    .map((match) => toRustCase(match[1] ?? "", "-"))
    .sort();
  assert.deepEqual(
    schema.$defs["pr-attention-reason"].enum.toSorted(),
    reasons,
  );

  const { watch, attention } = watchEventEmitters(
    rustFiles("crates/foremand/src"),
  );
  assert.deepEqual(
    rust.filter((event) => !watch.has(event)),
    [],
  );
  assert.deepEqual(
    reasons.filter((reason) => !attention.has(reason)),
    [],
  );

  const docs = [
    "references/events-mechanical.md",
    ...coordinatorFiles().filter((file) =>
      file.startsWith("references/event-"),
    ),
  ]
    .map((file) => readSkill(file))
    .join("\n");
  assert.deepEqual(documentedWatchEvents(docs), rust);
  assert.deepEqual(examples.events.map((event) => event.type).sort(), rust);
});
