import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, extname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import {
  extractCliSegmentsFromMarkdown,
  validateDocCliSegment,
} from "./support/doc-cli.ts";
import { locateMarkdownSection } from "./support/rust-inventory.ts";

const root = fileURLToPath(new URL("../", import.meta.url));
const docs = readdirSync(resolve(root, "docs"), {
  recursive: true,
  encoding: "utf8",
})
  .filter((path) => path.endsWith(".md"))
  .map((path) => `docs/${path}`);

function linkTargets(text: string): string[] {
  let fence: { character: string; length: number } | undefined;
  const prose = text
    .split("\n")
    .filter((line) => {
      const marker = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
      if (fence) {
        if (
          marker &&
          marker[1]![0] === fence.character &&
          marker[1]!.length >= fence.length &&
          marker[2]!.trim() === ""
        )
          fence = undefined;

        return false;
      }
      if (marker) {
        fence = { character: marker[1]![0]!, length: marker[1]!.length };

        return false;
      }

      return true;
    })
    .join("\n")
    .replace(/(`+)[\s\S]*?\1/g, "");
  const targets = [
    ...prose.matchAll(
      /!?\[[^\]\n]*\]\(\s*(<[^>\n]*>|[^\s)]+)(?:\s+["'][^\n]*?["'])?\s*\)/g,
    ),
    ...prose.matchAll(/^ {0,3}\[[^\]\n]+\]:\s*(<[^>\n]*>|\S+)/gm),
  ];

  return targets.map((match) => match[1]!.replace(/^<|>$/g, ""));
}

for (const file of ["README.md", "AGENTS.md", ...docs]) {
  test(`${file} relative links resolve to files and valid fragment targets`, () => {
    for (const target of linkTargets(
      readFileSync(resolve(root, file), "utf8"),
    )) {
      if (/^[a-z][a-z\d+.-]*:/i.test(target)) continue;
      const label = `${file}: ${target}`;
      assert.ok(!target.startsWith("/"), `absolute link: ${label}`);
      const hash = target.indexOf("#");
      const path = decodeURIComponent(
        hash < 0 ? target : target.slice(0, hash),
      );
      const destination = resolve(dirname(resolve(root, file)), path || ".");
      const resolved = path ? destination : resolve(root, file);
      assert.ok(existsSync(resolved), `missing target: ${label}`);
      if (hash < 0) continue;
      const fragment = decodeURIComponent(target.slice(hash + 1));
      if (extname(resolved) === ".json") {
        assert.ok(
          statSync(resolved).isFile(),
          `fragment needs a file: ${label}`,
        );
        assert.ok(fragment.startsWith("/"), `expected JSON pointer: ${label}`);
        let value: unknown = JSON.parse(readFileSync(resolved, "utf8"));
        for (const token of fragment.slice(1).split("/")) {
          const key = token.replaceAll("~1", "/").replaceAll("~0", "~");
          assert.ok(
            value !== null &&
              typeof value === "object" &&
              Object.hasOwn(value, key),
            `missing JSON pointer target: ${label}`,
          );
          value = (value as Record<string, unknown>)[key];
        }
        continue;
      }
      assert.ok(
        statSync(resolved).isFile() && extname(resolved) === ".md",
        `anchor needs a Markdown file: ${label}`,
      );
      assert.equal(
        locateMarkdownSection(
          readFileSync(resolved, "utf8"),
          decodeURIComponent(target.slice(hash + 1)),
        ),
        "found",
        `missing or ambiguous heading: ${label}`,
      );
    }
  });
}

test("documentation index links every documentation page", () => {
  const targets = linkTargets(
    readFileSync(resolve(root, "docs/README.md"), "utf8"),
  ).map((target) => resolve(root, "docs", target.split("#")[0]!));
  for (const file of docs.filter((file) => file !== "docs/README.md"))
    assert.ok(
      targets.includes(resolve(root, file)),
      `documentation index omits ${file}`,
    );
});

test("doc CLI validator rejects unknown root flags, short flags, chains, and trailing flags", () => {
  for (const bad of [
    "foreman --bogus",
    "foreman -x",
    "foreman --json bogus",
    "foreman run-diagnostic owner/repo (--command cmd | -- <ARGV>...) --bogus",
    "pair --bogus",
    "pair -x",
    "pair config models",
  ]) {
    assert.throws(() => validateDocCliSegment(bad), bad);
  }
  const chained = extractCliSegmentsFromMarkdown(
    "`foreman status --json && foreman bogus`\n\n```sh\nforeman status --json | foreman bogus\n```",
  );
  assert.equal(chained.length, 4);
  assert.throws(() => chained.forEach(validateDocCliSegment));
  for (const snippet of [
    "`foreman refine <REPO> <ISSUE> --apply <FILE|-> --bogus`",
    "`foreman design <REPO> <ISSUE> [--file | --bogus]`",
  ]) {
    const segments = extractCliSegmentsFromMarkdown(snippet);
    assert.equal(segments.length, 1, snippet);
    assert.throws(() => validateDocCliSegment(segments[0] ?? ""), snippet);
  }
});

const mirrorHygiene: [string, RegExp][] = [
  [
    "home directory",
    /\/Users\/|(?<![\w.~}-]|<[\w-]+>)\/home\/|\b[A-Za-z]:(?:\\+|\/)(?i:users)[\\/]/,
  ],
  [
    "temporary folder",
    /\/private\/tmp\/|\/var\/folders\/|(?<![\w.~}-]|<[\w-]+>)\/tmp\//,
  ],
  ["local state directory", /\/\.local\/state\//],
  ["private key", /-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY/],
  [
    "token",
    /\b(?:gh[pousr]_\w{20,}|github_pat_\w{20,}|sk-[\w-]{20,}|xox[abeoprs]-[\w-]{10,}|(?:AKIA|ASIA)[A-Z0-9]{16}|AIza[\w-]{30,})/,
  ],
];

function hygieneFindings(text: string): string[] {
  return text
    .split("\n")
    .flatMap((line, index) =>
      mirrorHygiene
        .filter(([, pattern]) => pattern.test(line))
        .map(([name]) => `${index + 1}: ${name}`),
    );
}

test("RFC hygiene rejects local paths and credentials inside fenced blocks", () => {
  const secret = "A1b2".repeat(10);
  const rejected: Record<string, string[]> = {
    "home directory": [
      "/Users/dev/repo",
      "file:///home/dev/repo",
      "echo result >/home/dev/report",
      String.raw`C:\Users\dev`,
      String.raw`C:\\Users\\dev`,
      String.raw`c:\users\dev`,
      "C:/USERS/dev",
    ],
    "temporary folder": [
      "/tmp/run",
      "echo result >/tmp/run/output",
      "echo result 2>>/tmp/run/output",
      "/private/tmp/run",
      "/var/folders/ab/run",
      "/private/var/folders/ab/run",
    ],
    "local state directory": ["~/.local/state/foreman/run"],
    "private key": ["", "OPENSSH ", "RSA "].map(
      (kind) => `-----BEGIN ${kind}${"PRIVATE KEY"}-----`,
    ),
    token: [
      `ghp_${secret}`,
      `ghs_${secret}`,
      `github_pat_${secret}`,
      `sk-ant-${secret}`,
      `xoxb-${secret}`,
      `AKIA${"A1B2".repeat(4)}`,
      `AIza${secret}`,
    ],
  };
  for (const [name, samples] of Object.entries(rejected))
    for (const sample of samples)
      assert.deepEqual(
        hygieneFindings(`# RFC\n\n\`\`\`sh\nrun "${sample}"\n\`\`\``),
        [`4: ${name}`],
        sample,
      );
  for (const text of [
    "~/.config/herdr-app/settings.json",
    "<run-dir>/tmp/output and <run-dir>/home/index.md",
    "docs/home/index.md and target/tmp/output",
    "https://example.com/home/page",
    "GET /users/{id} with a ghp_ token or an sk-ant- key",
  ])
    assert.deepEqual(hygieneFindings(text), [], text);
});

test("checked-in RFCs contain no local paths or credentials", () => {
  for (const file of docs.filter((file) => file.startsWith("docs/rfcs/")))
    assert.deepEqual(
      hygieneFindings(readFileSync(resolve(root, file), "utf8")),
      [],
      file,
    );
});

test("live documentation foreman and pair CLI spans exist in Rust CLIs", () => {
  const files = [
    "README.md",
    ...docs.filter(
      (file) =>
        !file.startsWith("docs/design/") && !file.startsWith("docs/rfcs/"),
    ),
  ];
  for (const file of files) {
    const text = readFileSync(resolve(root, file), "utf8");
    for (const segment of extractCliSegmentsFromMarkdown(text)) {
      assert.doesNotThrow(
        () => validateDocCliSegment(segment),
        `${file}: ${segment}`,
      );
    }
  }
});
