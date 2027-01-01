import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import commandResults from "../contract/schema/command-results.schema.json" with { type: "json" };
import { readRendered } from "./support/skill-text.ts";

const read = (file: string) => readFileSync(file, "utf8");

const schemas = [
  ...readdirSync("contract/schema").map((file) => `contract/schema/${file}`),
  "packages/pair/qa-scenario.schema.json",
].map((file) => JSON.parse(read(file)));
const vocabulary = new Set<string>();

function collect(value: unknown): void {
  if (!value || typeof value !== "object") return;
  const node = value as Record<string, unknown>;
  if (node.properties)
    for (const key of Object.keys(node.properties)) vocabulary.add(key);
  if (Array.isArray(node.enum))
    for (const item of node.enum)
      if (typeof item === "string") vocabulary.add(item);
  if (typeof node.const === "string") vocabulary.add(node.const);
  for (const child of Object.values(node)) collect(child);
}

for (const schema of schemas) collect(schema);
vocabulary.add("decisions_over_budget");

const texts: [string, string][] = [];
for (const skill of [
  "foreman",
  "foreman-coordinator",
  "foreman-investigate",
  "foreman-issue",
  "foreman-file",
  "foreman-schedule",
  "foreman-setup",
])
  for (const file of readdirSync(`skills/${skill}`, {
    recursive: true,
    encoding: "utf8",
  }).filter((file) => file.endsWith(".md") && !file.endsWith("enforcers.md")))
    for (const host of ["codex", "claude", "agy"] as const)
      texts.push([
        `${skill}/${file} (${host})`,
        readRendered(skill, file, host),
      ]);
texts.push(["refine prompt", read("crates/foremand/src/refine_prompt.md")]);

const hostToolIdentifiers = [
  "exec_command",
  "write_stdin",
  "spawn_agent",
  "reasoning_effort",
  "run_in_background",
  "timeout_ms",
  "run_command",
  "write_file",
  "read_file",
  "invoke_subagent",
  "followup_task",
  "send_message",
];
const referencedFilenames = [
  "package.json",
  "claude-settings.json",
  "checks.json",
  "pnpm-lock.yaml",
];
const nonSchema = new Set([...hostToolIdentifiers, ...referencedFilenames]);

test("named schema fields and values in skills and prompts exist", () => {
  const missing: string[] = [];
  for (const [file, text] of texts)
    for (const match of text.matchAll(/`([^`\n]+)`/g)) {
      const span = match[1]!.replace(/\[[^\]]*\]/g, "");
      if (
        !/^[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)*$/.test(span) ||
        (!span.includes("_") && !span.includes(".")) ||
        nonSchema.has(span)
      )
        continue;
      for (const segment of span.split("."))
        if (!vocabulary.has(segment))
          missing.push(`${file}: ${span} (${segment})`);
    }
  assert.deepEqual([...new Set(missing)].sort(), []);
});

const definitions = commandResults.$defs;
type Definition =
  keyof typeof definitions | "v2-routes:item" | "v2-reconcile:action";

test("single-word fields used by skill handoffs exist in their command result", () => {
  const dependencies: [string, Definition, string[], string?][] = [
    [
      "foreman",
      "v2-context",
      [
        "repo",
        "checkout",
        "branch",
        "head",
        "origin",
        "skill",
        "args_raw",
        "sources",
      ],
    ],
    ["foreman", "v2-routes", ["cwd", "host", "routes"]],
    [
      "foreman",
      "v2-routes:item",
      ["id", "kind", "available", "source", "target", "workflow", "fix"],
    ],
    [
      "foreman",
      "v2-routes:item",
      ["handoff", "handoff_repo_only"],
      "references/route-rules.md",
    ],
    [
      "foreman-coordinator",
      "v2-context",
      ["repo", "checkout", "sources", "args_raw"],
    ],
    [
      "foreman-coordinator",
      "bootstrap-startup",
      [
        "event_cursor",
        "status",
        "plan",
        "lanes",
        "pr_attention",
        "notices",
        "rate_limits",
        "sidecars",
        "broker",
        "authority",
        "readiness",
        "actions",
      ],
    ],
    [
      "foreman-coordinator",
      "Plan",
      ["batch", "refinable"],
      "references/playbook-founder-pause-or-continue.md",
    ],
    [
      "foreman-coordinator",
      "v2-governor-status",
      ["pressure", "active_coding_lanes", "build_slots"],
    ],
    ["foreman-coordinator", "v2-reconcile:action", ["guide", "command"]],
    [
      "foreman-coordinator",
      "DecideReport",
      ["heading"],
      "references/durable-writes-append-decision.md",
    ],
    [
      "foreman-coordinator",
      "v2-run-diagnostic",
      ["job_id", "exit_code", "timed_out", "stdout_summary"],
      "references/playbook-scratch-diagnosis.md",
    ],
    [
      "foreman-coordinator",
      "v2-handover",
      ["pull_requests"],
      "references/playbook-late-conflict.md",
    ],
    [
      "foreman-coordinator",
      "v2-handover",
      ["open_questions"],
      "references/playbook-recover-after-compaction.md",
    ],
    [
      "foreman-coordinator",
      "refine-payload",
      ["next", "complete"],
      "references/refine-once.md",
    ],
    [
      "foreman-coordinator",
      "refine-next",
      ["disposition", "reasons"],
      "references/refine-once.md",
    ],
    [
      "foreman-investigate",
      "v2-context",
      ["repo", "checkout", "sources", "args_raw"],
    ],
    [
      "foreman-investigate",
      "v2-run-diagnostic",
      ["job_id", "exit_code", "timed_out", "stdout_summary"],
    ],
    [
      "foreman-issue",
      "v2-context",
      ["repo", "checkout", "sources", "args_raw"],
    ],
    ["foreman-file", "v2-context", ["repo", "checkout", "sources", "args_raw"]],
    ["foreman-file", "Finding", ["subject"]],
    ["foreman-issue", "Finding", ["subject"]],
    [
      "foreman-schedule",
      "v2-context",
      ["repo", "checkout", "sources", "args_raw"],
    ],
    ["foreman-setup", "v2-context", ["repo", "checkout", "sources"]],
    ["foreman-setup", "v2-doctor", ["checks"]],
  ];
  for (const [skill, definition, fields, file] of dependencies) {
    const text = readRendered(skill, file);
    const variants =
      definition === "v2-reconcile:action"
        ? definitions["v2-reconcile"].properties.actions.items.oneOf
        : [
            definition === "v2-routes:item"
              ? definitions["v2-routes"].properties.routes.items
              : definitions[definition],
          ];
    for (const field of fields) {
      assert.ok(
        variants.every(
          (schema) =>
            "properties" in schema && Object.hasOwn(schema.properties, field),
        ),
        `${definition}.${field}`,
      );
      assert.ok(text.includes(`\`${field}\``), `${skill}: ${field}`);
    }
  }
});

test("the lane prompt and the Pair skills state the same lane result", () => {
  const [, prompt = ""] =
    /const LANE_RESULT_CONTRACT: &str = r#"([\s\S]*?)"#;/.exec(
      read("crates/foremand/src/harness.rs"),
    ) ?? [];
  const [object = ""] = /^\{$[\s\S]*?^\}$/m.exec(prompt) ?? [];
  const contract: unknown = JSON.parse(object);
  for (const file of [
    "implement/SKILL.md",
    "implement/references/findings.md",
    "land/SKILL.md",
  ]) {
    const text = read(`packages/pair/skills/${file}`);
    const stated = [...text.matchAll(/^```json\n([\s\S]*?)^```$/gm)]
      .map(([, json = ""]) => json)
      .filter((json) => /"outcome":\s*"[^"]*\|/.test(json))
      .map((json): unknown => JSON.parse(json));
    assert.deepEqual(stated, [contract], file);
  }
});

test("refine prompt retains Rust parser markers without pinning surrounding prose", () => {
  const prompt = read("crates/foremand/src/refine_prompt.md");
  for (const marker of [
    "Refinement path:",
    `Refinement path: <${REFINEMENT_MARKERS.paths.join("|")}>`,
    ...Object.values(REFINEMENT_MARKERS.evidence).map((type) => `\`${type}\``),
    ...Object.values(REFINEMENT_MARKERS.labels).map((label) => `${label}:`),
  ])
    assert.ok(prompt.includes(marker), marker);
  const parserDir = "crates/foreman-contract/src/refine";
  const parser = readdirSync(parserDir)
    .filter((name) => name.endsWith(".rs"))
    .map((name) => read(`${parserDir}/${name}`))
    .join("\n");
  for (const marker of [
    "Evidence plan (",
    "Intermittent;",
    "seam:",
    "bounded run:",
    "Empty touches:",
    "Dropped choice:",
    "Scope rationale:",
    "Commit boundary:",
  ]) {
    assert.ok(parser.includes(marker), `refine parser missing ${marker}`);
    assert.ok(prompt.includes(marker), `refine_prompt.md missing ${marker}`);
  }
});

const REFINEMENT_MARKERS = {
  paths: ["routine", "feature", "bug", "refactor", "architecture"],
  evidence: {
    bug: "bug",
    refactor: "refactor",
    architecture: "risky change",
    other: "other",
  },
  labels: {
    callers: "Callers",
    usage: "Usage sketch",
    alternatives: "Alternatives",
    selected: "Selected shape",
    settled: "Settled by",
    investigation: "Investigation",
  },
} as const;
