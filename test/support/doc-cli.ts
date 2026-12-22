import assert from "node:assert/strict";
import {
  pairCliSpanFlags,
  pairCliTree,
  rustCliSpanFlags,
  rustCliTree,
} from "./rust-inventory.ts";

const CLI_FENCE_LANGS = new Set(["", "sh", "bash", "zsh", "shell", "console"]);
const FOREMAN_SHORT_FLAGS = new Set(["-v", "-V", "-h"]);
const PAIR_SHORT_FLAGS = new Set(["-V", "-h"]);

const OPENERS: Record<string, "paren" | "bracket" | "angle"> = {
  "(": "paren",
  "[": "bracket",
  "<": "angle",
};
const CLOSERS: Record<string, "paren" | "bracket" | "angle"> = {
  ")": "paren",
  "]": "bracket",
  ">": "angle",
};

interface ChainState {
  quote: string | null;
  paren: number;
  bracket: number;
  angle: number;
}

interface FenceState {
  char: string;
  len: number;
  cli: boolean;
  lines: string[];
}

function stripShellComment(line: string): string {
  let quote: string | null = null;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (quote) {
      if (ch === quote) quote = null;
    } else if (ch === "'" || ch === '"') {
      quote = ch;
    } else if (ch === "#" && (i === 0 || /\s/.test(line[i - 1] ?? ""))) {
      return line.slice(0, i);
    }
  }

  return line;
}

function chainSeparatorLength(input: string, index: number): number {
  const two = input.slice(index, index + 2);
  if (two === "&&" || two === "||") return 2;
  const ch = input[index];

  return ch === ";" || ch === "|" ? 1 : 0;
}

function advanceChainState(state: ChainState, ch: string): boolean {
  if (state.quote) {
    if (ch === state.quote) state.quote = null;

    return true;
  }
  if (ch === "'" || ch === '"') {
    state.quote = ch;

    return true;
  }
  const open = OPENERS[ch];
  if (open) state[open]++;
  const close = CLOSERS[ch];
  if (close && state[close] > 0) state[close]--;

  return false;
}

function splitShellChains(input: string): string[] {
  const segments: string[] = [];
  const state: ChainState = { quote: null, paren: 0, bracket: 0, angle: 0 };
  let start = 0;
  for (let i = 0; i < input.length; i++) {
    const ch = input[i] ?? "";
    const inGroup = state.paren > 0 || state.bracket > 0 || state.angle > 0;
    if (advanceChainState(state, ch) || inGroup) continue;
    const sep = chainSeparatorLength(input, i);
    if (sep > 0) {
      segments.push(input.slice(start, i));
      start = i + sep;
      i += sep - 1;
    }
  }
  segments.push(input.slice(start));

  return segments.map((s) => s.trim().replace(/^\$\s+/, "")).filter(Boolean);
}

function joinShellLines(lines: string[]): string[] {
  const joined: string[] = [];
  let buffer = "";
  for (const raw of lines) {
    const trimmed = raw.trim();
    if (!buffer && (!trimmed || trimmed.startsWith("#"))) continue;
    if (trimmed.endsWith("\\")) {
      buffer += `${trimmed.slice(0, -1)} `;
    } else {
      joined.push(stripShellComment(`${buffer}${trimmed}`).trim());
      buffer = "";
    }
  }
  if (buffer.trim()) joined.push(stripShellComment(buffer).trim());

  return joined.filter(Boolean);
}

function isClosingFence(
  fence: FenceState,
  marker: RegExpExecArray | null,
): boolean {
  const ticks = marker?.[1];
  const rest = marker?.[2];

  return (
    !!ticks &&
    ticks[0] === fence.char &&
    ticks.length >= fence.len &&
    rest?.trim() === ""
  );
}

function collectFenceSegments(fence: FenceState, out: string[]): void {
  if (!fence.cli) return;
  for (const cmd of joinShellLines(fence.lines))
    out.push(...splitShellChains(cmd));
}

function collectInlineSegments(line: string, out: string[]): void {
  for (const match of line.matchAll(/`([^`\n]+)`/g)) {
    const span = match[1];
    if (span) out.push(...splitShellChains(span));
  }
}

function openFence(marker: RegExpExecArray): FenceState {
  const ticks = marker[1] ?? "```";
  const lang = (marker[2] ?? "").trim().split(/\s+/)[0]?.toLowerCase() ?? "";

  return {
    char: ticks[0] ?? "`",
    len: ticks.length,
    cli: CLI_FENCE_LANGS.has(lang),
    lines: [],
  };
}

export function extractCliSegmentsFromMarkdown(text: string): string[] {
  const out: string[] = [];
  let fence: FenceState | null = null;
  for (const line of text.split("\n")) {
    const marker = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (fence) {
      if (isClosingFence(fence, marker)) {
        collectFenceSegments(fence, out);
        fence = null;
      } else {
        fence.lines.push(line);
      }
      continue;
    }
    if (marker) {
      fence = openFence(marker);
      continue;
    }
    collectInlineSegments(line, out);
  }

  return out.filter((s) => s.startsWith("foreman ") || s.startsWith("pair "));
}

function stripParenthesizedDoubleDashAlt(segment: string): string {
  return segment.replace(/\(\s*[^()]*\|\s*--\s+[^()]*\)/g, (group) =>
    group.replace(/\|\s*--\s+[^)]+/, ""),
  );
}

function beforeDoubleDashArgs(segment: string): string {
  return segment.split(" -- ")[0] ?? segment;
}

function normalizeSynopsisSegment(segment: string): string {
  return beforeDoubleDashArgs(stripParenthesizedDoubleDashAlt(segment))
    .replaceAll("[", " ")
    .replaceAll("]", " ")
    .replaceAll("(", " ")
    .replaceAll(")", " ")
    .replace(/\s+\|\s+/g, " ")
    .trim();
}

function validateLeadingRootFlags(
  binary: "foreman" | "pair",
  tokens: string[],
  raw: string,
): number {
  const tree = binary === "foreman" ? rustCliTree() : pairCliTree();
  const shortFlags =
    binary === "foreman" ? FOREMAN_SHORT_FLAGS : PAIR_SHORT_FLAGS;
  const rootLong = new Set([...tree.flags, "--help", "--version"]);
  let idx = 1;
  while (idx < tokens.length) {
    const token = tokens[idx] ?? "";
    if (!token.startsWith("-")) break;
    if (token.startsWith("--")) {
      const eq = token.indexOf("=");
      const flag = eq >= 0 ? token.slice(0, eq) : token;
      assert.ok(
        rootLong.has(flag),
        `${raw}: unknown ${binary} root flag ${flag}`,
      );
      idx += eq < 0 && tree.valueFlags.has(flag) ? 2 : 1;
    } else {
      assert.ok(
        shortFlags.has(token),
        `${raw}: unknown ${binary} short flag ${token}`,
      );
      idx++;
    }
  }

  return idx;
}

export function validateDocCliSegment(segment: string): void {
  const binary = segment.startsWith("foreman ") ? "foreman" : "pair";
  const normalized = normalizeSynopsisSegment(segment);
  const tokens = normalized.split(/\s+/).filter(Boolean);
  const nextIdx = validateLeadingRootFlags(binary, tokens, segment);
  const rest = tokens.slice(nextIdx);
  const first = rest[0];
  if (!first || first === "…" || first.startsWith("<")) return;
  const cleanedRest = rest.filter((tok) => tok !== "--help");
  const candidate = `${binary} ${cleanedRest.join(" ")}`;
  if (binary === "foreman") rustCliSpanFlags(candidate);
  else pairCliSpanFlags(candidate);
}
