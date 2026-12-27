import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

/** Rules for `cargo tree --format "{p}|{f}"` lines of the shipped packages. */
export const shippedGraphRules: readonly [string, RegExp][] = [
  [
    "test-only crate in the shipped graph",
    /^foreman-(?:e2e|bench|test-support)\s/,
  ],
  [
    "test-support feature in the shipped graph",
    /\|(?:[^|]*,)?test-support(?:,|\s|$)/,
  ],
];

function allowLint(lint: string): RegExp {
  return new RegExp(
    String.raw`#!?\[[^\]]*\b(?:allow|expect)\([^)]*\bclippy::${lint}\b[^)]*\)[^\]]*\]`,
    "g",
  );
}

const fossilComments = new RegExp(
  [
    "`src/[a-zA-Z0-9_/-]+\\.ts(?::\\d+(?:-\\d+)?)?`",
    String.raw`\bpackages/pair/bin/[a-zA-Z0-9_./-]*`,
    String.raw`\bTrack 5A\b`,
    String.raw`\bWave 4[A-Z]?\b`,
    String.raw`\bmigration_tracker\.md\b`,
    String.raw`(?<!-)\b[CHM]-\d+\b`,
  ].join("|"),
  "g",
);

const ratchets = [
  {
    key: "allowTooManyArgs",
    label: "#[allow/expect(clippy::too_many_arguments)]",
    part: "code",
    pattern: allowLint("too_many_arguments"),
  },
  {
    key: "allowUnnecessaryCast",
    label: "#[allow/expect(clippy::unnecessary_cast)]",
    part: "code",
    pattern: allowLint("unnecessary_cast"),
  },
  {
    key: "allowTypeComplexity",
    label: "#[allow/expect(clippy::type_complexity)]",
    part: "code",
    pattern: allowLint("type_complexity"),
  },
  {
    key: "rustfmtSkip",
    label: "#[rustfmt::skip]",
    part: "code",
    pattern: /#!?\[[^\]]*\brustfmt::skip\b[^\]]*\]/g,
  },
  {
    key: "fossilComments",
    label: "Rust fossil comments",
    part: "comments",
    pattern: fossilComments,
  },
] as const;

const OVERSIZED_TEST_LINES = 200;
const budgetKeys = [
  ...ratchets.map(({ key }) => key),
  "oversizedTestFns",
] as const;

export type RustSourceBudget = Record<(typeof budgetKeys)[number], number>;

export function isRustSourceBudget(
  value: Record<string, unknown>,
): value is Record<string, unknown> & RustSourceBudget {
  return budgetKeys.every((key) => {
    const count = value[key];

    return typeof count === "number" && Number.isInteger(count) && count >= 0;
  });
}

const rustTokens = new RegExp(
  [
    String.raw`^\uFEFF?#![ \t]*/(?![/*])[^\r\n]*`,
    String.raw`//[^\r\n]*`,
    String.raw`/\*`,
    String.raw`\b[bc]?r(?<hashes>#*)"[\s\S]*?"\k<hashes>`,
    String.raw`"(?:\\[\s\S]|[^"\\])*"`,
    String.raw`'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|[^\r\n])|[^'\\\r\n])'`,
  ].join("|"),
  "gu",
);

function blockCommentEnd(source: string, start: number): number {
  const delimiters = /\/\*|\*\//g;
  delimiters.lastIndex = start;
  let depth = 1;
  for (
    let token = delimiters.exec(source);
    token;
    token = delimiters.exec(source)
  ) {
    depth += token[0] === "/*" ? 1 : -1;
    if (depth === 0) return delimiters.lastIndex;
  }

  return source.length;
}

function splitRustSource(source: string) {
  const tokens = new RegExp(rustTokens);
  const code: string[] = [];
  const comments: string[] = [];
  const masked: string[] = [];
  let end = 0;
  for (let token = tokens.exec(source); token; token = tokens.exec(source)) {
    const start = token.index;
    const before = source.slice(end, start);
    if (token[0] === "/*")
      tokens.lastIndex = blockCommentEnd(source, tokens.lastIndex);
    end = tokens.lastIndex;
    const text = source.slice(start, end);
    code.push(before);
    masked.push(before, text.replace(/[^\n]/g, " "));
    if (token[0].startsWith("/")) comments.push(text);
  }
  code.push(source.slice(end));
  masked.push(source.slice(end));

  return {
    code: code.join(" "),
    comments: comments.join("\n"),
    masked: masked.join(""),
  };
}

function groupEnd(masked: string, open: number): number {
  const delimiters = /[([{]|[)\]}]/g;
  delimiters.lastIndex = open;
  let depth = 0;
  for (
    let token = delimiters.exec(masked);
    token;
    token = delimiters.exec(masked)
  ) {
    depth += "([{".includes(token[0]) ? 1 : -1;
    if (depth === 0) return delimiters.lastIndex;
  }

  return masked.length;
}

function bodyStart(masked: string, signature: number): number | undefined {
  const tokens = /->|\p{XID_Continue}\s*!\s*\{|[<>([{;]/gu;
  tokens.lastIndex = signature;
  let generics = 0;
  for (let token = tokens.exec(masked); token; token = tokens.exec(masked)) {
    if (token[0] === ";") return undefined;
    if (token[0] === "{" && generics === 0) return token.index;
    if (token[0] === "<") generics += 1;
    else if (token[0] === ">") generics -= 1;
    else if (token[0] !== "->")
      tokens.lastIndex = groupEnd(masked, tokens.lastIndex - 1);
  }

  return undefined;
}

function lineCount(text: string): number {
  return text.split("\n").length;
}

function oversizedTestFns(masked: string): string[] {
  const testAttribute =
    /#\s*\[\s*(?:::\s*)?(?:[\p{XID_Continue}#$]+\s*::\s*)*(?:r#)?test\s*(?=[\]([{])/gu;
  const attribute = /\s*#\s*(?=\[)/y;
  const signature =
    /\s*(?:pub\s*\([^)]*\)\s*|(?:pub|const|async|unsafe|extern)\s+)*fn\s+(?<name>[^\s(<]+)/y;
  const findings = new Set<string>();
  for (const { index } of masked.matchAll(testAttribute)) {
    attribute.lastIndex = index;
    while (attribute.test(masked)) {
      signature.lastIndex = groupEnd(masked, attribute.lastIndex);
      attribute.lastIndex = signature.lastIndex;
    }
    const name = signature.exec(masked)?.groups?.["name"];
    if (name === undefined) continue;
    const open = bodyStart(masked, signature.lastIndex);
    if (open === undefined) continue;
    const span = lineCount(masked.slice(open, groupEnd(masked, open)));
    if (span < OVERSIZED_TEST_LINES) continue;
    const line = lineCount(masked.slice(0, signature.lastIndex));
    findings.add(
      `${line} ${name} (${span}-line body, limit ${OVERSIZED_TEST_LINES - 1})`,
    );
  }

  return [...findings];
}

function scanRustSourceRatchets(cratesDir: string) {
  const scans = ratchets.map((rule) => {
    const files: string[] = [];

    return { ...rule, total: 0, files };
  });
  const oversized: string[] = [];
  const entries = readdirSync(cratesDir, { recursive: true, encoding: "utf8" })
    .filter((e) => e.endsWith(".rs") && !e.startsWith("target/"))
    .sort((a, b) => a.localeCompare(b, "en"));
  for (const rel of entries) {
    const parts = splitRustSource(readFileSync(join(cratesDir, rel), "utf8"));
    for (const scan of scans) {
      const count = parts[scan.part].match(scan.pattern)?.length ?? 0;
      if (count === 0) continue;
      scan.total += count;
      scan.files.push(`crates/${rel} (${count})`);
    }
    for (const finding of oversizedTestFns(parts.masked))
      oversized.push(`crates/${rel}:${finding}`);
  }

  return [
    ...scans,
    {
      key: "oversizedTestFns" as const,
      label: `Rust test functions with bodies of ${OVERSIZED_TEST_LINES} or more lines`,
      total: oversized.length,
      files: oversized,
    },
  ];
}

export function checkRustSourceBudget(
  cratesDir: string,
  budget: RustSourceBudget,
  update: boolean,
) {
  const counts: RustSourceBudget = {
    allowTooManyArgs: 0,
    allowUnnecessaryCast: 0,
    allowTypeComplexity: 0,
    rustfmtSkip: 0,
    fossilComments: 0,
    oversizedTestFns: 0,
  };
  let over = false;
  let under = false;
  for (const { key, label, total, files } of scanRustSourceRatchets(
    cratesDir,
  )) {
    counts[key] = total;
    const expected = budget[key];
    if (total > expected) {
      over = true;
      console.error(
        `${label}: ${total} found, budget ${expected}; remove new ones:\n${files.join("\n")}`,
      );
    }
    if (total < expected) {
      under = true;
      if (!update)
        console.error(
          `${label} dropped to ${total} (budget ${expected}); lower it with \`pnpm lint:rust-budget\``,
        );
    }
  }

  return { counts, over, under };
}
