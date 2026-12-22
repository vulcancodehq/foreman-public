import assert from "node:assert/strict";
import { basename, dirname, join } from "node:path";
import { findBlock, toRustCase } from "./rust-cli-tree.ts";
import {
  rustCode,
  topLevelRustTokens,
  type RustCode,
} from "./rust-inventory.ts";

function isTestAttribute(attribute: string): boolean {
  if (/^\s*(?:tokio\s*::\s*)?test\s*(?:\(|$)/.test(attribute)) return true;
  if (!/^\s*cfg\s*\(/.test(attribute)) return false;
  const predicates =
    /\bfeature\s*=\s*"test-support"|\btest\b(?!\s*=)|\bnot\s*\(|"test-support"|[()]/g;
  const negated: boolean[] = [];
  for (const [part] of attribute.matchAll(predicates)) {
    if (part.endsWith("("))
      negated.push(Boolean(negated.at(-1)) !== part.startsWith("not"));
    else if (part === ")") negated.pop();
    else if (!negated.at(-1) && part !== '"test-support"') return true;
  }

  return false;
}

function rustOuterAttributes(
  source: string,
  start: number,
): { end: number; testOnly: boolean } {
  const opening = /\s*#\[/y;
  const bracket = /\[|\]/g;
  let end = start;
  let testOnly = false;
  opening.lastIndex = start;
  while (opening.test(source)) {
    const body = opening.lastIndex;
    bracket.lastIndex = body;
    let depth = 1;
    while (depth > 0) {
      const token = bracket.exec(source);
      if (!token) throw new Error("unclosed Rust attribute");
      depth += token[0] === "[" ? 1 : -1;
    }
    end = bracket.lastIndex;
    testOnly ||= isTestAttribute(source.slice(body, end - 1));
    opening.lastIndex = end;
  }

  return { end, testOnly };
}

function productionSource(source: string): {
  code: string;
  testModules: TestModule[];
} {
  const cleaned = source.replace(
    /\/\*[\s\S]*?\*\/|\/\/[^\n]*|\b[bc]?r(?<hashes>#*)"[^]*?"\k<hashes>|"(?:\\[\s\S]|[^"\\])*"|'(?:\\.|[^'\\\r\n])'/g,
    (literal) =>
      literal === '"test-support"' ? literal : literal.replace(/[^\r\n]/g, " "),
  );
  const attributes = /#\[/g;
  const production: string[] = [];
  const testModules: TestModule[] = [];
  let start = 0;
  for (
    let match = attributes.exec(cleaned);
    match;
    match = attributes.exec(cleaned)
  ) {
    const { end, testOnly } = rustOuterAttributes(cleaned, match.index);
    attributes.lastIndex = end;
    if (!testOnly) continue;
    const itemStart = end + (/^\s*/.exec(cleaned.slice(end))?.[0].length ?? 0);
    const tail = cleaned.slice(itemStart);
    const item = /^[^;{]*([;{])/.exec(tail);
    assert.ok(item, "missing Rust item after test attribute");
    const external = /^(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+(\w+)\s*;$/.exec(
      item[0],
    )?.[1];
    if (external) {
      const prefix = source.slice(match.index, end);
      testModules.push({
        name: external,
        override: /#\[path\s*=\s*"([^"]+)"\]/.exec(prefix)?.[1],
      });
    }
    production.push(cleaned.slice(start, match.index));
    start = itemStart + item[0].length;
    if (item[1] === "{") {
      const body = findBlock(tail, /^[^;{]*\{/);
      assert.ok(body !== null, "unclosed Rust test item");
      start += body.length + 1;
    }
    attributes.lastIndex = start;
  }
  production.push(cleaned.slice(start));

  return { code: production.join("\n"), testModules };
}

interface TestModule {
  name: string;
  override: string | undefined;
}

function productionSources(files: Iterable<[string, string]>): string {
  const excludedFiles = new Set<string>();
  const excludedDirs = new Set<string>();
  const code = new Map<string, string>();
  for (const [file, source] of files) {
    const production = productionSource(source);
    code.set(file, production.code);
    const name = basename(file, ".rs");
    const dir = dirname(file);
    const moduleDir = ["lib", "main", "mod"].includes(name)
      ? dir
      : join(dir, name);
    for (const module of production.testModules) {
      const stem = join(moduleDir, module.name);
      const testFile = module.override
        ? join(dir, module.override)
        : stem + ".rs";
      const testDir =
        basename(testFile) === "mod.rs"
          ? dirname(testFile)
          : join(dirname(testFile), basename(testFile, ".rs"));
      excludedFiles.add(testFile);
      excludedDirs.add(testDir);
    }
  }

  return [...code]
    .flatMap(([file, source]) => {
      if (excludedFiles.has(file)) return [];
      for (
        let dir = dirname(file);
        dir !== "." && dir !== dirname(dir);
        dir = dirname(dir)
      )
        if (excludedDirs.has(dir)) return [];

      return [source];
    })
    .join("\n");
}

function boundary(code: RustCode, start: number, delimiters: string[]): number {
  for (const index of topLevelRustTokens(code, start, code.tokens.length)) {
    if (delimiters.includes(code.tokens[index] ?? "")) return index;
  }

  return code.tokens.length;
}

function matchBody(code: RustCode, index: number): number {
  const { tokens, ends } = code;
  const first = boundary(code, index + 1, ["{", ";"]);
  const next = (ends.get(first) ?? first) + 1;

  return tokens[next] === "{" ? next : first;
}

function matchArmEnd(
  code: RustCode,
  index: number,
  bodyEnd: number,
): number | undefined {
  const { tokens, ends } = code;
  if (index === bodyEnd || tokens[index] === ",") return index;
  if (tokens[index] !== "{") return undefined;
  const next = (ends.get(index) ?? index) + 1;
  if (next === bodyEnd || tokens[next] === ",") return next;
  if (tokens[next] === "else" || tokens[next] === "{") return undefined;

  return tokens[boundary(code, next, [",", "=>", "}"])] === "=>"
    ? next
    : undefined;
}

function* matchArms(
  code: RustCode,
  body: number,
): Generator<{ start: number; arrow: number; end: number }> {
  const bodyEnd = code.ends.get(body);
  if (bodyEnd === undefined) return;
  let start = body + 1;
  let arrow = -1;
  for (const index of topLevelRustTokens(code, start, bodyEnd + 1)) {
    if (code.tokens[index] === "=>") arrow = index;
    else if (arrow >= start) {
      const end = matchArmEnd(code, index, bodyEnd);
      if (end === undefined) continue;
      yield { start, arrow, end };
      start = end === index ? index + 1 : end;
    }
  }
}

function markMatchPatterns(
  code: RustCode,
  body: number,
  excluded: Uint8Array,
): void {
  for (const { start, arrow } of matchArms(code, body)) {
    excluded.fill(1, start, arrow);
  }
}

const patternEnds = new Map([
  ["use", [";"]],
  ["let", ["=", ";"]],
  ["for", ["in", ";", "{"]],
]);

function patternLocations(code: RustCode): Uint8Array {
  const { tokens, ends } = code;
  const excluded = new Uint8Array(tokens.length);
  for (const [index, token] of tokens.entries()) {
    if (excluded[index]) continue;
    const delimiters = patternEnds.get(token);
    if (delimiters) {
      const end = boundary(code, index + 1, delimiters);
      if (end < tokens.length) excluded.fill(1, index, end);
    } else if (token === "matches" && tokens[index + 1] === "!") {
      excluded.fill(1, index, (ends.get(index + 2) ?? index + 2) + 1);
    } else if (token === "match") {
      markMatchPatterns(code, matchBody(code, index), excluded);
    }
  }

  return excluded;
}

function isComparison(tokens: string[], start: number, end: number): boolean {
  let left = start - 1;
  let right = end;
  while (tokens[left] === "(" && tokens[right] === ")") {
    left--;
    right++;
    if (tokens[left] === "Some") left--;
  }

  const op = (token: string | undefined) => token === "==" || token === "!=";

  return op(tokens[left]) || op(tokens[right]);
}

function isConstructor(code: RustCode, start: number): boolean {
  const { tokens, ends } = code;
  if (tokens[start] !== "{" && tokens[start] !== "(") return false;
  const end = ends.get(start);
  if (
    end === undefined ||
    end <= start + 1 ||
    isComparison(tokens, start - 3, end + 1)
  )
    return false;

  return !hasRestPattern(code, start, end);
}

function hasRestPattern(code: RustCode, start: number, end: number): boolean {
  const { tokens } = code;
  for (const index of topLevelRustTokens(code, start + 1, end)) {
    if (
      tokens[index] === ".." &&
      (index + 1 === end || tokens[index + 1] === ",")
    )
      return true;
  }

  return false;
}

function variantAt(tokens: string[], index: number): string | undefined {
  const variant = tokens[index + 2];

  return tokens[index + 1] === "::" && variant && /^[A-Z]\w*$/.test(variant)
    ? variant
    : undefined;
}

function reasonField(
  code: RustCode,
  fields: number,
): [number, number] | undefined {
  const end = code.ends.get(fields);
  if (end === undefined) return undefined;
  for (let start = fields + 1; start < end;) {
    const next = boundary(code, start, [",", "}"]);
    if (code.tokens[start] === "reason") {
      return [code.tokens[start + 1] === ":" ? start + 2 : start, next];
    }
    start = next + 1;
  }

  return undefined;
}

function tailExpression(code: RustCode, start: number, end: number): number {
  let tail = start;
  for (const index of topLevelRustTokens(code, start, end)) {
    if (code.tokens[index] === ";") tail = index + 1;
  }

  return tail;
}

function attentionReasonValue(
  code: RustCode,
  start: number,
  end: number,
): string | undefined {
  const { tokens, ends } = code;
  if (tokens[start] === "Some" && ends.get(start + 1) === end - 1) {
    return attentionReasonValue(
      code,
      start + 2,
      tokens[end - 2] === "," ? end - 2 : end - 1,
    );
  }
  if (tokens[start] === "{" && ends.get(start) === end - 1) {
    return attentionReasonValue(
      code,
      tailExpression(code, start + 1, end - 1),
      end - 1,
    );
  }

  return end === start + 3 && tokens[start] === "PrAttentionReason"
    ? variantAt(tokens, start)
    : undefined;
}

function addAttentionReason(
  code: RustCode,
  [start, end]: [number, number],
  attention: Set<string>,
): void {
  const variant = attentionReasonValue(code, start, end);
  if (variant) attention.add(toRustCase(variant, "-"));
}

function addAttentionField(
  code: RustCode,
  fields: number,
  attention: Set<string>,
): void {
  if (code.tokens[fields] !== "{") return;
  const field = reasonField(code, fields);
  if (field) addAttentionReason(code, field, attention);
}

function returnedReasonMatch(
  code: RustCode,
  index: number,
): number | undefined {
  const { tokens, ends } = code;
  if (tokens[index + 2] !== "=" || tokens[index + 3] !== "match")
    return undefined;
  const body = matchBody(code, index + 3);
  const close = ends.get(body);
  if (
    close === undefined ||
    tokens.slice(close + 1, close + 4).join(" ") !== "; Self {"
  )
    return undefined;
  const field = reasonField(code, close + 3);
  if (
    !field ||
    field[1] !== field[0] + 1 ||
    tokens[field[0]] !== tokens[index + 1]
  )
    return undefined;

  return body;
}

function addAttentionConversion(
  code: RustCode,
  index: number,
  attention: Set<string>,
): void {
  const { tokens, ends } = code;
  if (
    tokens.slice(index, index + 8).join(" ") !==
    "impl From < PrAttention > for Attention {"
  )
    return;
  const end = ends.get(index + 7);
  if (end === undefined) return;
  for (let start = index + 8; start < end; start++) {
    if (tokens[start] !== "let") continue;
    const body = returnedReasonMatch(code, start);
    if (body === undefined) continue;
    for (const arm of matchArms(code, body)) {
      addAttentionReason(code, [arm.arrow + 1, arm.end], attention);
    }
  }
}

export function watchEventEmitters(files: Iterable<[string, string]>): {
  watch: Set<string>;
  attention: Set<string>;
} {
  const code = rustCode(productionSources(files));
  const excluded = patternLocations(code);
  const watch = new Set<string>();
  const attention = new Set<string>();
  for (const [index, type] of code.tokens.entries()) {
    if (excluded[index]) continue;
    if (type === "impl") addAttentionConversion(code, index, attention);
    if (type === "Attention") addAttentionField(code, index + 1, attention);
    if (type !== "WatchEvent") continue;
    const variant = variantAt(code.tokens, index);
    if (!variant || !isConstructor(code, index + 3)) continue;
    watch.add(toRustCase(variant, "_"));
    if (variant === "PrAttentionChanged")
      addAttentionField(code, index + 3, attention);
  }

  return { watch, attention };
}
