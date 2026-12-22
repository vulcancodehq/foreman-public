import { readFileSync, readdirSync } from "node:fs";
import { parse, stringify } from "yaml";

export type SkillHost = "claude" | "codex" | "agy";

function parseHostDirective(value: string): SkillHost | null {
  return value === "claude" || value === "codex" || value === "agy"
    ? value
    : null;
}

function stepHostBlock(
  state: { active: SkillHost | null; lines: string[] },
  line: string,
  meta: { path: string; host: SkillHost },
): void {
  const opening = /^<!-- host:(.*?) -->$/.exec(line);
  if (opening) {
    const target = parseHostDirective(opening[1] ?? "");
    if (state.active || !target)
      throw new Error(`${meta.path}: invalid host block: ${line}`);
    state.active = target;

    return;
  }
  if (line === "<!-- /host -->") {
    if (!state.active)
      throw new Error(`${meta.path}: unmatched host block end`);
    state.active = null;

    return;
  }
  if (state.active === null || state.active === meta.host)
    state.lines.push(line);
}

function renderHostMarkdown(
  path: string,
  content: string,
  host: SkillHost,
): string {
  const state: { active: SkillHost | null; lines: string[] } = {
    active: null,
    lines: [],
  };
  for (const line of content.split("\n"))
    stepHostBlock(state, line, { path, host });
  if (state.active) throw new Error(`${path}: unclosed host block`);

  return state.lines.join("\n");
}

function addClaudeFrontmatter(text: string): string {
  const match = /^(---\n)([\s\S]*?)(\n---)/.exec(text);
  if (!match?.[1] || match[2] === undefined || !match[3])
    throw new Error("SKILL.md: missing frontmatter");
  const metadata = match[2].replace(/^disable-model-invocation:.*\n?/gm, "");

  return (
    `${match[1]}${metadata}\ndisable-model-invocation: true${match[3]}` +
    text.slice(match[0].length)
  );
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function renderOpenAiYaml(path: string, content: string): string {
  const metadata: unknown = parse(content);
  if (!isPlainRecord(metadata))
    throw new Error(`${path}: expected metadata mapping`);
  const existingPolicy = isPlainRecord(metadata.policy) ? metadata.policy : {};

  return stringify({
    ...metadata,
    policy: { ...existingPolicy, allow_implicit_invocation: false },
  });
}

export function renderSkill(
  files: Map<string, string>,
  host: SkillHost,
): Map<string, string> {
  const result = new Map<string, string>();
  for (const [path, content] of files) {
    if (host !== "codex" && path.startsWith("agents/")) continue;
    if (host !== "claude" && path === "claude-settings.json") continue;
    let text = /\.(md|mdx|markdown)$/.test(path)
      ? renderHostMarkdown(path, content, host)
      : content;
    if (path === "SKILL.md" && host === "claude")
      text = addClaudeFrontmatter(text);
    if (path === "agents/openai.yaml") text = renderOpenAiYaml(path, text);
    result.set(path, text);
  }

  return result;
}

function headingSlug(text: string): string {
  return text
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}_ -]/gu, "")
    .replaceAll(" ", "-");
}

interface FenceState {
  character: string;
  length: number;
}

function closesFence(raw: string, fence: FenceState): boolean {
  const closing = /^ {0,3}(`{3,}|~{3,})[ \t]*$/.exec(raw)?.[1];

  return (
    closing !== undefined &&
    closing[0] === fence.character &&
    closing.length >= fence.length
  );
}

function opensFence(raw: string): FenceState | null {
  const opening = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(raw);
  const marker = opening?.[1];
  const rest = opening?.[2] ?? "";
  if (!marker || (marker[0] === "`" && rest.includes("`"))) return null;

  return { character: marker[0] ?? "`", length: marker.length };
}

function advanceScanState(
  state: { fence: FenceState | null; comment: boolean },
  raw: string,
): boolean {
  if (state.fence) {
    if (closesFence(raw, state.fence)) state.fence = null;

    return true;
  }
  if (state.comment) {
    if (raw.includes("-->")) state.comment = false;

    return true;
  }
  if (/^ {0,3}<!--/.test(raw)) {
    state.comment = !raw.includes("-->");

    return true;
  }
  const opened = opensFence(raw);
  if (opened) {
    state.fence = opened;

    return true;
  }

  return false;
}

export function locateMarkdownSection(
  source: string,
  anchor: string,
): "found" | "unlocatable" {
  const headings: string[] = [];
  const state: { fence: FenceState | null; comment: boolean } = {
    fence: null,
    comment: false,
  };
  for (const raw of source.replace(/\r\n?/g, "\n").split("\n")) {
    if (advanceScanState(state, raw)) continue;
    const heading = /^ {0,3}(#{1,6})(?:[ \t]+(.*)|$)/.exec(raw);
    if (!heading) continue;
    const text = (heading[2] ?? "").replace(/[ \t]+#+[ \t]*$/, "").trim();
    headings.push(headingSlug(text));
  }

  return headings.filter((slug) => slug === anchor).length === 1
    ? "found"
    : "unlocatable";
}

export function readRendered(
  directory: string,
  file = "SKILL.md",
  host: SkillHost = "codex",
): string {
  const rendered = renderSkill(
    new Map([[file, readFileSync(`skills/${directory}/${file}`, "utf8")]]),
    host,
  ).get(file);
  if (rendered === undefined)
    throw new Error(`missing rendered file: ${directory}/${file}`);

  return rendered;
}

export function readSkill(
  file = "SKILL.md",
  host: SkillHost = "codex",
): string {
  return readRendered("foreman-coordinator", file, host);
}

export function coordinatorFiles(): string[] {
  return [
    "SKILL.md",
    ...readdirSync("skills/foreman-coordinator/references")
      .filter((file) => file.endsWith(".md") && file !== "enforcers.md")
      .map((file) => `references/${file}`),
  ];
}

export function coordinatorText(): string {
  return coordinatorFiles()
    .map((file) => readSkill(file))
    .join("\n")
    .replace(/^### [^\n]+\n\n/gm, "")
    .replace(/\[([^\]\n]+)\]\((?!https?:)[^)]+\)/g, "$1")
    .replaceAll("](../../../contract/", "](../../contract/");
}
