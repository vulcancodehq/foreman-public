import { readFileSync } from "node:fs";

export interface CommandNode {
  flags: Set<string>;
  valueFlags: Set<string>;
  subcommands: Map<string, CommandNode>;
  optionalSubcommand?: boolean;
}

export interface ResolvedCliSpan {
  command: string;
  path: string[];
  flags: Set<string>;
}

const FOREMAN_CLI_SOURCES = [
  "lib",
  "goal_flags",
  "admin",
  "check",
  "tracker",
  "refine_measure",
  "routes",
  "local_inspect/context",
  "local_inspect/ci_profile",
  "local_inspect/diagnostic",
  "local_inspect/repo_config",
  "local_inspect/repo_rpc",
  "local_inspect/reports",
  "doctor/mod",
  "upgrade/mod",
  "skills",
  "roles",
].map((name) => `crates/foreman-cli/src/${name}.rs`);

export const toRustCase = (name: string, sep: "-" | "_"): string =>
  name.replace(/([a-z0-9])([A-Z])/g, `$1${sep}$2`).toLowerCase();

export function stripLineComments(source: string): string {
  return source.replace(
    /'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\r\n])'|"(?:\\[\s\S]|[^"\\])*"|\/\/[^\r\n]*/g,
    (match) => (match.startsWith("//") ? "" : match),
  );
}

const CLOSERS = { "{": "}", "(": ")", "[": "]" } as const;
const RUST_LITERAL_Y =
  /'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\r\n])'|"(?:\\[\s\S]|[^"\\])*"/y;

function skipStringOrChar(source: string, index: number): number {
  const ch = source[index];
  if (ch !== '"' && ch !== "'") return -1;
  RUST_LITERAL_Y.lastIndex = index;
  const match = RUST_LITERAL_Y.exec(source);

  return match ? index + match[0].length - 1 : -1;
}

function findMatchingDelimiter(
  source: string,
  openIndex: number,
  openChar: "{" | "(" | "[",
): number {
  const closeChar = CLOSERS[openChar];
  let depth = 0;
  for (let i = openIndex; i < source.length; i++) {
    const skipped = skipStringOrChar(source, i);
    if (skipped >= 0) {
      i = skipped;
      continue;
    }
    if (source[i] === openChar) depth++;
    else if (source[i] === closeChar && --depth === 0) return i;
  }

  return -1;
}

export function findBlock(source: string, headerRe: RegExp): string | null {
  const match = headerRe.exec(source);
  if (!match) return null;
  const openBrace = source.indexOf("{", match.index + match[0].length - 1);
  const closeBrace =
    openBrace < 0 ? -1 : findMatchingDelimiter(source, openBrace, "{");

  return closeBrace < 0 ? null : source.slice(openBrace + 1, closeBrace);
}

function bracketDelta(line: string): number {
  let delta = 0;
  for (let i = 0; i < line.length; i++) {
    const skipped = skipStringOrChar(line, i);
    if (skipped >= 0) {
      i = skipped;
      continue;
    }
    if (line[i] === "[") delta++;
    else if (line[i] === "]") delta--;
  }

  return delta;
}

interface ExtractedFlag {
  flag: string;
  global: boolean;
}

function extractArgInnerFlags(
  inner: string,
  fieldName: string,
): ExtractedFlag[] {
  const flags: ExtractedFlag[] = [];
  const global = /\bglobal\s*=\s*true\b/.test(inner);
  const explicitLong = /\blong\s*=\s*"([^"]+)"/.exec(inner)?.[1];
  if (explicitLong) flags.push({ flag: `--${explicitLong}`, global });
  else if (/\blong\b/.test(inner))
    flags.push({ flag: `--${fieldName.replaceAll("_", "-")}`, global });
  for (const aliasMatch of inner.matchAll(/\balias\s*=\s*"([^"]+)"/g)) {
    if (aliasMatch[1]) flags.push({ flag: `--${aliasMatch[1]}`, global });
  }

  return flags;
}

function extractArgAttrFlags(
  attrs: string,
  fieldName: string,
): ExtractedFlag[] {
  const flags: ExtractedFlag[] = [];
  let cursor = 0;
  while (cursor < attrs.length) {
    const idx = attrs.indexOf("#[arg(", cursor);
    if (idx < 0) break;
    const parenOpen = idx + "#[arg".length;
    const parenClose = findMatchingDelimiter(attrs, parenOpen, "(");
    if (parenClose < 0) break;
    flags.push(
      ...extractArgInnerFlags(
        attrs.slice(parenOpen + 1, parenClose),
        fieldName,
      ),
    );
    cursor = parenClose + 1;
  }

  return flags;
}

interface ParsedStruct {
  flags: Set<string>;
  globalFlags: Set<string>;
  valueFlags: Set<string>;
  flattenRefs: string[];
  subcommandRefs: { name: string; optional: boolean }[];
}

const emptyStruct = (): ParsedStruct => ({
  flags: new Set<string>(),
  globalFlags: new Set<string>(),
  valueFlags: new Set<string>(),
  flattenRefs: [],
  subcommandRefs: [],
});

const isBoolField = (rawType: string, attrBuffer: string): boolean =>
  rawType.trim() === "bool" ||
  /\baction\s*=\s*(?:clap::)?ArgAction::(?:SetTrue|SetFalse|Count)\b/.test(
    attrBuffer,
  );

function recordField(
  field: { attrBuffer: string; fieldName: string; rawType: string },
  node: ParsedStruct,
): void {
  const innerType = /(?:(?:Option|Box)<)*([A-Z][A-Za-z0-9]*)/.exec(
    field.rawType,
  )?.[1];
  if (innerType && /#\[command\([\s\S]*?\bflatten\b/.test(field.attrBuffer))
    node.flattenRefs.push(innerType);
  if (innerType && /#\[command\([\s\S]*?\bsubcommand\b/.test(field.attrBuffer))
    node.subcommandRefs.push({
      name: innerType,
      optional: field.rawType.trimStart().startsWith("Option<"),
    });
  const takesValue = !isBoolField(field.rawType, field.attrBuffer);
  for (const { flag, global } of extractArgAttrFlags(
    field.attrBuffer,
    field.fieldName,
  )) {
    (global ? node.globalFlags : node.flags).add(flag);
    if (takesValue) node.valueFlags.add(flag);
  }
}

function parseStructFields(body: string): ParsedStruct {
  const node = emptyStruct();
  let attrBuffer = "";
  let bracketDepth = 0;
  for (const raw of body.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    if (bracketDepth > 0 || line.startsWith("#[")) {
      attrBuffer += `\n${line}`;
      bracketDepth += bracketDelta(line);
      continue;
    }
    const fieldMatch =
      /^(?:pub(?:\([^)]*\))?\s+)?([a-z_][a-z0-9_]*)\s*:\s*([^,]+)/.exec(line);
    if (fieldMatch?.[1] && fieldMatch[2]) {
      recordField(
        { attrBuffer, fieldName: fieldMatch[1], rawType: fieldMatch[2] },
        node,
      );
      attrBuffer = "";
    }
  }

  return node;
}

interface ParsedEnumVariant {
  name: string;
  node: ParsedStruct;
}

function skipAttrsAndWs(body: string, start: number): number {
  let i = start;
  while (i < body.length) {
    const ch = body[i] ?? "";
    if (/[\s,]/.test(ch)) {
      i++;
      continue;
    }
    if (ch === "#" && body[i + 1] === "[") {
      const close = findMatchingDelimiter(body, i + 1, "[");
      i = close < 0 ? body.length : close + 1;
      continue;
    }
    break;
  }

  return i;
}

function parseVariantPayload(
  body: string,
  cursor: number,
): { node: ParsedStruct; nextCursor: number } {
  const next = body[cursor];
  if (next === "{") {
    const close = findMatchingDelimiter(body, cursor, "{");
    if (close < 0) return { node: emptyStruct(), nextCursor: body.length };

    return {
      node: parseStructFields(body.slice(cursor + 1, close)),
      nextCursor: close + 1,
    };
  }
  if (next === "(") {
    const close = findMatchingDelimiter(body, cursor, "(");
    if (close < 0) return { node: emptyStruct(), nextCursor: body.length };
    const node = emptyStruct();
    const typeName = /(?:(?:Option|Box)<)*([A-Z][A-Za-z0-9]*)/.exec(
      body.slice(cursor + 1, close).trim(),
    )?.[1];
    if (typeName) node.flattenRefs.push(typeName);

    return { node, nextCursor: close + 1 };
  }

  return { node: emptyStruct(), nextCursor: cursor };
}

function parseEnumVariants(body: string): ParsedEnumVariant[] {
  const variants: ParsedEnumVariant[] = [];
  let cursor = 0;
  while (cursor < body.length) {
    cursor = skipAttrsAndWs(body, cursor);
    if (cursor >= body.length) break;
    const nameMatch = /^([A-Z][A-Za-z0-9]*)\s*/.exec(body.slice(cursor));
    if (!nameMatch?.[1]) break;
    cursor += nameMatch[0].length;
    const { node, nextCursor } = parseVariantPayload(body, cursor);
    variants.push({ name: toRustCase(nameMatch[1], "-"), node });
    cursor = nextCursor;
  }

  return variants;
}

interface ClapTables {
  structs: Map<string, ParsedStruct>;
  enums: Map<string, ParsedEnumVariant[]>;
}

interface MergeContext {
  tables: ClapTables;
  visited: Set<string>;
  scopeGlobals: Set<string>;
  scopeGlobalValues: Set<string>;
}

function collectKind<T>(
  combined: string,
  kind: "struct" | "enum",
  parse: (block: string) => T,
): Map<string, T> {
  const out = new Map<string, T>();
  const re = new RegExp(
    `(?:pub(?:\\([^)]*\\))?\\s+)?${kind}\\s+([A-Z][A-Za-z0-9]*)\\s*\\{`,
    "g",
  );
  for (const match of combined.matchAll(re)) {
    const name = match[1];
    if (!name) continue;
    const block = findBlock(
      combined.slice(match.index),
      new RegExp(`${kind}\\s+${name}\\s*\\{`),
    );
    if (block !== null) out.set(name, parse(block));
  }

  return out;
}

const collectTables = (combined: string) => ({
  structs: collectKind(combined, "struct", parseStructFields),
  enums: collectKind(combined, "enum", parseEnumVariants),
});

function copyParsedFlags(
  parsed: ParsedStruct,
  target: CommandNode,
  ctx: MergeContext,
): void {
  for (const flag of parsed.flags) target.flags.add(flag);
  for (const flag of parsed.globalFlags) {
    target.flags.add(flag);
    ctx.scopeGlobals.add(flag);
    if (parsed.valueFlags.has(flag)) ctx.scopeGlobalValues.add(flag);
  }
  for (const flag of parsed.valueFlags) target.valueFlags.add(flag);
}

function mergeStruct(
  parsed: ParsedStruct,
  target: CommandNode,
  ctx: MergeContext,
): void {
  copyParsedFlags(parsed, target, ctx);
  for (const ref of parsed.flattenRefs) {
    if (ctx.visited.has(ref)) continue;
    ctx.visited.add(ref);
    const child = ctx.tables.structs.get(ref);
    if (child) mergeStruct(child, target, ctx);
  }
  for (const { name: enumRef, optional } of parsed.subcommandRefs) {
    const variants = ctx.tables.enums.get(enumRef);
    if (!variants)
      throw new Error(`missing Rust Subcommand enum ${enumRef} in CLI sources`);
    if (optional) target.optionalSubcommand = true;
    for (const variant of variants) {
      const child: CommandNode = {
        flags: new Set<string>(ctx.scopeGlobals),
        valueFlags: new Set<string>(ctx.scopeGlobalValues),
        subcommands: new Map<string, CommandNode>(),
      };
      mergeStruct(variant.node, child, {
        tables: ctx.tables,
        visited: new Set<string>(),
        scopeGlobals: new Set<string>(ctx.scopeGlobals),
        scopeGlobalValues: new Set<string>(ctx.scopeGlobalValues),
      });
      target.subcommands.set(variant.name, child);
    }
  }
}

export function buildCliTree(sources: readonly string[]): CommandNode {
  const combined = sources
    .map((file) => stripLineComments(readFileSync(file, "utf8")))
    .join("\n\n");
  const { structs, enums } = collectTables(combined);
  const cli = structs.get("Cli");
  if (!cli) throw new Error("missing struct Cli in Rust CLI sources");
  const tables: ClapTables = { structs, enums };
  const root: CommandNode = {
    flags: new Set<string>(),
    valueFlags: new Set<string>(),
    subcommands: new Map<string, CommandNode>(),
  };
  mergeStruct(cli, root, {
    tables,
    visited: new Set<string>(),
    scopeGlobals: new Set<string>(),
    scopeGlobalValues: new Set<string>(),
  });

  return root;
}

let cachedForemanTree: CommandNode | undefined;

export function rustCliTree(): CommandNode {
  cachedForemanTree ??= buildCliTree(FOREMAN_CLI_SOURCES);

  return cachedForemanTree;
}
