import {
  coordinatorFiles,
  coordinatorText,
  locateMarkdownSection,
  readRendered,
  readSkill,
} from "./support/skill-text.ts";
import { dirname, resolve, relative, join } from "node:path";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { parse } from "yaml";
import startupPayloads from "./fixtures/startup-context.json" with { type: "json" };
import {
  rustAuthorityActions,
  rustCliSpanFlags,
  rustWatchEventTypes,
} from "./support/rust-inventory.ts";

const directory = "skills/foreman-coordinator";
const skill = coordinatorText();
const refinePrompt = readFileSync(
  "crates/foremand/src/refine_prompt.md",
  "utf8",
);
const watchEvents = rustWatchEventTypes();
const authorityActions = rustAuthorityActions();

function spans(source = skill): string[] {
  return [...source.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]!);
}

function assertSafeGitReads(source: string): void {
  for (const command of [
    "git show <sha>:<path>",
    "git show <sha>:<dir>",
    "git show <sha>:",
    "git grep -F <pattern> <sha> -- <paths>",
    "git log --oneline -n 20",
  ])
    assert.ok(spans(source).includes(command), command);
  assert.ok(spans(source).includes("git ls-tree"));
  for (const command of spans(source).filter((span) =>
    span.startsWith("git -C "),
  )) {
    assert.equal(command, "git -C <checkout> fetch origin");
  }
}

test("event references retain judgement coverage for every Rust WatchEvent variant", () => {
  const section = readSkill("references/events-mechanical.md");
  const judgement = coordinatorFiles()
    .filter((file) => file.startsWith("references/event-"))
    .flatMap((file) =>
      [...readSkill(file).matchAll(/^### `([^`]+)`$/gm)].map(
        (match) => match[1]!,
      ),
    );
  assert.deepEqual(
    judgement.sort(),
    [
      "lane_exited",
      "pr_opened",
      "pr_conflict_detected",
      "pr_attention_changed",
      "check_failed",
      "review_changes_requested",
      "health_changed",
      "notice_emitted",
      "rate_limit_alert",
      "host_pressure_changed",
    ].sort(),
  );
  const mechanicalMatch =
    /Mechanical and informational events \(([^)]+)\)/.exec(section);
  assert.ok(
    mechanicalMatch?.[1],
    "missing Mechanical and informational events list",
  );
  const mechanical = spans(mechanicalMatch[1]);
  assert.deepEqual(
    [...new Set([...judgement, ...mechanical])].sort(),
    [...watchEvents].sort(),
  );
  assert.ok(spans(section).includes("foreman reconcile"));
});

test("prescribed Foreman calls exist in Rust CLI and every flag is supported", () => {
  for (const host of ["claude", "codex", "agy"] as const) {
    const rendered = coordinatorFiles()
      .map((file) => readSkill(file, host))
      .join("\n");
    for (const span of spans(rendered).filter((item) =>
      item.startsWith("foreman "),
    )) {
      assert.doesNotThrow(() => rustCliSpanFlags(span), `${host}: ${span}`);
    }
  }
  assert.throws(() => rustCliSpanFlags("foreman status <repo> --version"));
  assert.throws(() => rustCliSpanFlags("foreman authority bogus <repo>"));
  assert.throws(() => rustCliSpanFlags("foreman authority role bogus"));
  assert.throws(() =>
    rustCliSpanFlags("foreman measure ticket <repo> --publish"),
  );
  assert.throws(() =>
    rustCliSpanFlags("foreman context --unknown-context-flag"),
  );
  assert.ok(spans().some((s) => s.startsWith("foreman bootstrap ")));
  assert.ok(
    spans().some((s) =>
      s.startsWith("foreman events <repo> --since <event_cursor> --json"),
    ),
  );
  assert.ok(
    spans().some((s) =>
      s.startsWith("foreman launch <repo> <issue1> <issue2>"),
    ),
  );
  for (const obsolete of [
    "watch-service",
    "prepare-diagnostic-seed",
    "--automated-read",
    "--record",
    "run-pr-check",
    "run-check",
    "visual-gate",
  ]) {
    assert.ok(!skill.includes(obsolete), `obsolete reference: ${obsolete}`);
  }
});

test("coordinator and drafter retain safe git read guidance", () => {
  assertSafeGitReads(skill);
  assertSafeGitReads(refinePrompt);
});

test("coordinator routes tracker writes through the documented commands", () => {
  assert.doesNotMatch(skill, /gh issue (?:edit|create)/);
  for (const span of spans().filter((item) => item.startsWith("gh "))) {
    if (span === "gh api") continue;
    if (
      span ===
      "gh run view <run> --repo <repo> --job <job> --log-failed | tail -n 200"
    )
      continue;
    assert.match(span, /^gh (?:issue view|issue list|pr view|pr list)\b/, span);
  }
  for (const command of [
    "foreman issue-write <repo> <issue> --append-decision --by <founder|coordinator>",
    "foreman hold <repo> <issue> --until <blocker> --reason <text> --json",
    "foreman issue-write <repo> --create --basis <blocking|incident|founder-request> --title '<summary>'",
  ])
    assert.ok(skill.includes(command), command);
});

test("coordinator names recovery markers without forwarding availability flags", () => {
  assert.ok(
    spans().includes(
      "foreman context --skill coordinator --args-file <args-file> --json",
    ),
  );
  for (const command of spans().filter((text) => text.startsWith("foreman ")))
    assert.ok(!/--(?:afk|interactive)\b/.test(command), command);
});

test("coordinator authority classification names every Rust AuthorityAction class", () => {
  const policy = [
    "references/grant-policy.md",
    "references/grant-policy-extended.md",
    "references/grant-policy-reserved.md",
  ]
    .map((file) => readSkill(file))
    .join("\n");
  for (const action of authorityActions) {
    assert.ok(policy.includes("`" + action + "`"), action);
  }
});

test("packaged skill YAML frontmatter parses cleanly and keeps argument-hint a string", () => {
  for (const name of readdirSync("skills")) {
    const raw = readFileSync(join("skills", name, "SKILL.md"), "utf8");
    const match = /^---\n([\s\S]*?)\n---/.exec(raw);
    assert.ok(match?.[1], `${name}: missing YAML frontmatter`);
    const frontmatter: unknown = parse(match[1]);
    assert.ok(
      typeof frontmatter === "object" && frontmatter !== null,
      `${name}: frontmatter must be a mapping`,
    );
    assert.ok(
      "name" in frontmatter && frontmatter.name === name,
      `${name}: frontmatter name mismatch`,
    );
    if ("argument-hint" in frontmatter) {
      assert.equal(
        typeof frontmatter["argument-hint"],
        "string",
        `${name}: argument-hint must parse as a YAML string`,
      );
    }
  }
});

test("coordinator playbooks are reachable through named references", () => {
  assert.deepEqual(
    JSON.parse(readFileSync(join(directory, "claude-settings.json"), "utf8")),
    {
      hooks: {
        SessionStart: [
          {
            matcher: "compact",
            hooks: [{ type: "command", command: "foreman recovery-prompt" }],
          },
        ],
      },
    },
  );
  const reachable = new Set(["SKILL.md"]);
  for (const file of reachable) {
    const text = readSkill(file);
    for (const match of text.matchAll(/\[[^\]\n]+\]\(([^)]+)\)/g)) {
      const target = match[1]!;
      if (!target.includes(".md") || /^https?:/.test(target)) continue;
      const [path, anchor] = target.split("#");
      const absolute = resolve(directory, dirname(file), path!);
      const destination = relative(resolve(directory), absolute);
      if (destination.startsWith("..")) continue;
      assert.ok(anchor, `${file}: reference needs a named anchor: ${target}`);
      assert.equal(
        locateMarkdownSection(readSkill(destination), anchor),
        "found",
        `${file}: missing heading: ${target}`,
      );
      reachable.add(destination);
    }
  }
  assert.ok(reachable.has("references/durable-writes-founder-notification.md"));
  for (const file of coordinatorFiles().filter((file) =>
    file.startsWith("references/playbook-"),
  ))
    assert.ok(reachable.has(file), `unlinked from coordinator core: ${file}`);
});

test("reconcile guides resolve within the rendered coordinator reference budget on every host", () => {
  const source = readFileSync(
    "crates/foremand/src/core/reconcile_guide.rs",
    "utf8",
  );
  const guides = [...source.matchAll(/"(references\/[^"#]+\.md)#([^"]+)"/g)];
  assert.ok(guides.length > 0, "missing reconcile guide targets");
  const files = coordinatorFiles().filter((file) =>
    file.startsWith("references/"),
  );
  for (const host of ["claude", "codex", "agy"] as const) {
    const rendered = new Map(
      files.map((file) => [file, readSkill(file, host)]),
    );
    for (const [, file, anchor] of guides) {
      const guide = rendered.get(file!);
      assert.ok(guide, `${host}: missing guide ${file}`);
      assert.equal(
        locateMarkdownSection(guide, anchor!),
        "found",
        `${host}: ${file}#${anchor}`,
      );
    }
    for (const [file, content] of rendered) {
      const limit = file === "references/refine-candidates.md" ? 2_500 : 3_072;
      const bytes = Buffer.byteLength(content);
      assert.ok(
        bytes < limit,
        `${host}: ${file} is ${bytes} bytes (limit: <${limit})`,
      );
    }
  }
});

test("rendered entry and coordinator startup stay within host budgets", (t) => {
  const hostBudgets = {
    claude: { skillDirectory: ".claude/skills", coordinatorBytes: 4_500 },
    codex: { skillDirectory: ".agents/skills", coordinatorBytes: 5_500 },
    agy: { skillDirectory: ".gemini/config/skills", coordinatorBytes: 4_500 },
  } as const;
  const tokenLimit = 10_000;
  const overBudget: string[] = [];
  for (const host of ["claude", "codex", "agy"] as const) {
    const budget = hostBudgets[host];
    const entry = readRendered("foreman", "SKILL.md", host);
    const core = readSkill("SKILL.md", host);
    for (const [file, text, limit] of [
      ["foreman/SKILL.md", entry, 3_000],
      ["foreman-coordinator/SKILL.md", core, budget.coordinatorBytes],
    ] as const) {
      const bytes = Buffer.byteLength(text);
      if (bytes > limit)
        overBudget.push(`${host}: ${file} is ${bytes} bytes (limit: ${limit})`);
    }
    const skillBytes = [
      entry,
      core,
      readSkill("references/launch-and-refine.md", host),
      readSkill("references/refine-once.md", host),
    ].reduce((bytes, text) => bytes + Buffer.byteLength(text), 0);
    const payloadBytes = Object.values(startupPayloads).reduce(
      (bytes, payload) => {
        const stdout = JSON.stringify(payload)
          .replaceAll("{host}", host)
          .replaceAll("{skill-directory}", budget.skillDirectory)
          .replaceAll("{skill-prefix}", host === "codex" ? "$" : "/");

        return bytes + Buffer.byteLength(stdout) + 1;
      },
      0,
    );
    const estimatedTokens = (skillBytes + payloadBytes) / 2.75;
    const estimate = `${host}: ${estimatedTokens.toFixed(1)} estimated tokens`;
    t.diagnostic(estimate);
    if (estimatedTokens >= tokenLimit)
      overBudget.push(`${estimate} (must be under ${tokenLimit})`);

    const startup = core.split("\n### Startup reads\n")[1]?.split("\n### ")[0];
    assert.ok(startup, `${host}: startup section`);
    assert.deepEqual(
      [...new Set(startup.match(/references\/[\w-]+\.md/g))],
      ["references/launch-and-refine.md"],
      `${host}: startup references`,
    );
    assert.match(core, /^### Delegated-question pass$/m);
  }
  assert.deepEqual(overBudget, [], "Startup context exceeds its budget");
});
