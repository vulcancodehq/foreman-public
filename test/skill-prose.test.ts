import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { dirname, join, normalize } from "node:path";
import { test } from "node:test";
import { renderSkill } from "./support/rust-inventory.ts";

const prohibition = /\b(?:never|do not|must not|may not|cannot|don't)\b/i;
const positional =
  /\b(?:above|below|earlier|later in this skill|(?:step|rung|section|paragraph|item) \d+|the next section|preceding section|following section)\b/i;
const hostToken =
  /\$ARGUMENTS|Skill tool|Agent tool|Monitor|spawn_agent|exec_command|write_stdin|run_in_background|run_command|write_file|read_file|invoke_subagent/;

function files(directory: string): Map<string, string> {
  const result = new Map<string, string>();

  function visit(relative: string) {
    for (const entry of readdirSync(join(directory, relative), {
      withFileTypes: true,
    })) {
      const path = join(relative, entry.name);
      if (entry.isDirectory()) visit(path);
      else result.set(path, readFileSync(join(directory, path), "utf8"));
    }
  }

  visit("");

  return result;
}

function sentences(text: string): string[] {
  return text.split(/\n\s*\n/).flatMap((paragraph) => {
    const units = paragraph.trim().startsWith("|")
      ? paragraph.split("\n").flatMap((line) => line.split(/(?<!\\)\|/))
      : [paragraph];

    return units.flatMap((unit) => {
      const source = unit.replace(/\s+/g, " ").trim();
      const masked = source.replace(/(`+)([\s\S]*?)\1/g, (code) =>
        "x".repeat(code.length),
      );
      const result: string[] = [];
      let start = 0;
      for (const match of masked.matchAll(/[.!?](?=\s|$)/g)) {
        result.push(source.slice(start, match.index + 1).trim());
        start = match.index + 1;
      }
      result.push(source.slice(start).trim());

      return result.filter((sentence) => prohibition.test(sentence));
    });
  });
}

const slug = (heading: string) =>
  heading
    .toLowerCase()
    .replace(/[^\p{L}\p{N}_ -]/gu, "")
    .replaceAll(" ", "-");

function findings(rendered: Map<string, string>): string[] {
  const result: string[] = [];
  const seen = new Set<string>();
  for (const [file, text] of rendered) {
    if (!/\.(md|mdx|markdown)$/.test(file) || file.endsWith("enforcers.md"))
      continue;
    for (const sentence of sentences(text)) {
      const key = sentence.toLowerCase();
      if (seen.has(key)) result.push(`${file}: duplicate rule: ${sentence}`);
      seen.add(key);
    }
    const prose = text
      .replace(/^```[^\n]*\n[\s\S]*?^```\s*$/gm, "")
      .replace(/(`+)([\s\S]*?)\1/g, "");
    for (const line of prose.split("\n"))
      if (positional.test(line))
        result.push(`${file}: positional reference: ${line}`);
    for (const match of text.matchAll(/\[[^\]\n]+\]\(([^)]+)\)/g)) {
      const target = match[1]!;
      if (/^https?:/.test(target)) continue;
      const [path, anchor] = target.split("#");
      const destination = normalize(join(dirname(file), path!));
      if (destination.startsWith("..")) {
        result.push(`${file}: link escapes rendered skill: ${target}`);
        continue;
      }
      if (!/\.(md|mdx|markdown)$/.test(path!)) {
        if (!rendered.has(destination))
          result.push(`${file}: missing asset: ${target}`);
        continue;
      }
      if (!anchor) {
        result.push(`${file}: missing named anchor: ${target}`);
        continue;
      }
      const headings = [
        ...(rendered.get(destination) ?? "").matchAll(/^#{1,6} (.+)$/gm),
      ].map((m) => slug(m[1]!));
      if (!headings.includes(anchor))
        result.push(`${file}: missing destination: ${target}`);
    }
  }

  return result;
}

test("prose validation rejects duplicate rules, positional references and broken anchors", () => {
  assert.match(
    findings(new Map([["SKILL.md", "Never retry.\n\nNever retry."]]))[0]!,
    /duplicate rule/,
  );
  for (const text of [
    "Read the section below.",
    "Use rung 2.",
    "Continue with step 3.",
  ])
    assert.match(
      findings(new Map([["SKILL.md", text]]))[0]!,
      /positional reference/,
    );
  assert.match(
    findings(
      new Map([["SKILL.md", "Read [rules](references/rules.md#rules)."]]),
    )[0]!,
    /missing destination/,
  );
  assert.match(
    findings(
      new Map([
        [
          "references/events.md",
          "[schema](../../../contract/schema/event.json)",
        ],
      ]),
    )[0]!,
    /link escapes rendered skill/,
  );
  assert.match(
    findings(new Map([["SKILL.md", "[settings](settings.json)"]]))[0]!,
    /missing asset/,
  );
  assert.deepEqual(
    findings(
      new Map([["SKILL.md", "Read `above` or run:\n\n```sh\nstep 2\n```"]]),
    ),
    [],
  );
});

function assertHostRenderIsolation(
  rendered: Map<string, string>,
  host: "claude" | "codex" | "agy",
): void {
  assert.ok(rendered.has("SKILL.md"));
  const skillMd = rendered.get("SKILL.md") ?? "";
  if (host === "claude") {
    assert.match(skillMd, /^disable-model-invocation: true$/m);
    assert.equal(rendered.has("agents/openai.yaml"), false);
    for (const text of rendered.values())
      assert.doesNotMatch(
        text,
        /spawn_agent|exec_command|write_stdin|run_command|write_file|read_file|invoke_subagent/,
      );

    return;
  }
  assert.equal(rendered.has("claude-settings.json"), false);
  if (host === "codex") {
    assert.match(
      rendered.get("agents/openai.yaml") ?? "",
      /allow_implicit_invocation: false/,
    );
    for (const text of rendered.values())
      assert.doesNotMatch(
        text,
        /\$ARGUMENTS|Skill tool|Agent tool|Monitor|run_in_background|run_command|write_file|read_file|invoke_subagent/,
      );

    return;
  }
  assert.equal(rendered.has("agents/openai.yaml"), false);
  assert.doesNotMatch(skillMd, /^disable-model-invocation:/m);
  for (const text of rendered.values())
    assert.doesNotMatch(
      text,
      /\$ARGUMENTS|Skill tool|Agent tool|Monitor|run_in_background|spawn_agent|exec_command|write_stdin/,
    );
}

for (const skill of readdirSync("skills")) {
  const source = files(join("skills", skill));

  test(`${skill} keeps host tool syntax inside host blocks`, () => {
    for (const [file, text] of source) {
      if (!file.endsWith(".md") || file.endsWith("enforcers.md")) continue;
      const neutral = text.replace(
        /^<!-- host:[^\n]+ -->\n[\s\S]*?^<!-- \/host -->$/gm,
        "",
      );
      assert.doesNotMatch(neutral, hostToken, file);
    }
  });

  for (const host of ["claude", "codex", "agy"] as const)
    test(`${skill} ${host} rules occur once and use resolvable named anchors`, () => {
      const rendered = renderSkill(source, host);
      assert.deepEqual(findings(rendered), []);
      assertHostRenderIsolation(rendered, host);
    });
}
