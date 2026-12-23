import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const TEMPLATES = join(import.meta.dirname, "license-templates");

/** Approved licenses and the templates that together make up their full text. */
const LICENSE_TEMPLATES: Readonly<Record<string, readonly string[]>> = {
  "0BSD": ["0BSD"],
  "Apache-2.0": ["Apache-2.0"],
  "Apache-2.0 WITH LLVM-exception": ["Apache-2.0", "LLVM-exception"],
  "BSD-2-Clause": ["BSD-2-Clause"],
  "BSD-3-Clause": ["BSD-3-Clause"],
  "BSL-1.0": ["BSL-1.0"],
  "CDLA-Permissive-2.0": ["CDLA-Permissive-2.0"],
  ISC: ["ISC"],
  MIT: ["MIT"],
  "MIT-0": ["MIT-0"],
  "Unicode-3.0": ["Unicode-3.0"],
  Unlicense: ["Unlicense"],
  Zlib: ["Zlib"],
};

/** Reduces text to lowercase words, each preceded by one space. */
function words(text: string): string {
  const found = text.toLowerCase().match(/[a-z0-9]+/g) ?? [];

  return found.map((word) => ` ${word}`).join("");
}

/**
 * Compiles a complete license body. `{{a|b}}` lists the accepted wordings and
 * `{{...}}` stands for a name of up to 20 words.
 */
function compileTemplate(name: string): RegExp {
  const body = readFileSync(join(TEMPLATES, `${name}.txt`), "utf8")
    .split(/\{\{(.*?)\}\}/)
    .map((part, index) => {
      if (index % 2 === 0) return words(part);
      if (part === "...") return "(?: [a-z0-9]+){1,20}?";

      return `(?:${part.split("|").map(words).join("|")})`;
    });

  return new RegExp(`${body.join("")}(?: |$)`);
}

const LICENSE_TEXTS = Object.entries(LICENSE_TEMPLATES).map(
  ([license, templates]) => [license, templates.map(compileTemplate)] as const,
);

export const APPROVED_LICENSES: ReadonlySet<string> = new Set(
  Object.keys(LICENSE_TEMPLATES),
);

/** Lists the approved licenses whose complete text appears in `text`. */
export function recognizedLicenses(text: string): string[] {
  const plain = words(text);

  return LICENSE_TEXTS.filter(([, patterns]) =>
    patterns.every((pattern) => pattern.test(plain)),
  ).map(([license]) => license);
}

const IDENTIFIER_RE = /^(?!(?:AND|OR|WITH)$)[A-Za-z0-9][A-Za-z0-9.+-]*$/;

/**
 * Returns licenses from `accepted` that together satisfy the SPDX `expression`,
 * or undefined when none do. Throws when the expression does not parse. The
 * legacy `/` separator means `OR`.
 */
export function selectLicenses(
  expression: string,
  accepted: ReadonlySet<string>,
): string[] | undefined {
  const tokens = expression.match(/[()/]|[^\s()/]+/g) ?? [];
  let position = 0;

  function take(...expected: string[]): boolean {
    const found = expected.includes(tokens[position] ?? "");
    if (found) position++;

    return found;
  }

  function identifier(): string {
    const token = tokens[position++] ?? "";
    assert.match(
      token,
      IDENTIFIER_RE,
      `Invalid SPDX expression: ${expression}`,
    );

    return token;
  }

  function term(): string[] | undefined {
    if (take("(")) {
      const inner = either();
      assert.ok(take(")"), `Unbalanced SPDX expression: ${expression}`);

      return inner;
    }
    const id = identifier();
    const license = take("WITH") ? `${id} WITH ${identifier()}` : id;

    return accepted.has(license) ? [license] : undefined;
  }

  function both(): string[] | undefined {
    let selected = term();
    while (take("AND")) {
      const next = term();
      selected = selected && next && [...selected, ...next];
    }

    return selected;
  }

  function either(): string[] | undefined {
    let selected = both();
    while (take("OR", "/")) {
      const next = both();
      selected ??= next;
    }

    return selected;
  }

  const selected = either();
  assert.equal(
    position,
    tokens.length,
    `Invalid SPDX expression: ${expression}`,
  );

  return selected;
}
