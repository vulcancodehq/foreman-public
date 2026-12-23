import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import {
  checkRustSourceBudget,
  shippedGraphRules,
} from "../scripts/rust-source-ratchets.ts";

const source = String.raw`
//! Track 5A and migration_tracker.md
#![expect(clippy::type_complexity)]

/* packages/pair/bin/check.mjs /* H-7 */ C-11 */
#[cfg_attr(unix, expect(clippy::unnecessary_cast))]
#[allow(clippy::unnecessary_cast, reason = "brackets [ ) ] and escaped quote \"")]
#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
fn fixture<'a>(input: &'a str) {
    // #[expect(clippy::type_complexity)] X-H-24, UTF-8, SHA-256, 2026-12-17
    /* #[allow(clippy::unnecessary_cast)] */
    let _ = "// src/ordinary.ts C-24 #[rustfmt::skip]";
    let _ = r##"
        touches: [src/fixture.ts]
        "# // H-80 #[expect(clippy::type_complexity)]
        /* Wave 4 */
    "##;
    let _ = br#"// packages/pair/bin/check.mjs"#;
    let _ = cr#"// migration_tracker.md"#;
    let _ = '"'; // Wave 4 and M-3
    let _ = input; // #[rustfmt::skip]
}
`;

const suppression = "#[allow(clippy::too_many_arguments)]";
const cases = [
  [
    "mixed Rust source",
    source,
    {
      allowTooManyArgs: 1,
      allowUnnecessaryCast: 2,
      allowTypeComplexity: 1,
      rustfmtSkip: 1,
      fossilComments: 7,
    },
  ],
  ["block comment", `/* ${suppression} */`, {}],
  ["trailing comment", `const _: () = (); // ${suppression}`, {}],
  ["string literal", `const _: &str = "${suppression}";`, {}],
  ["raw string literal", `const _: &str = r#"\n${suppression}\n"#;`, {}],
  [
    "parentheses in a reason before the lint name",
    '#[allow(reason = "see f(x)", clippy::too_many_arguments)]\nfn fixture() {}',
    { allowTooManyArgs: 1 },
  ],
  ["bare fixture path", "// touches src/a.ts", {}],
  ["porting reference", "/// Port of `src/shared.ts`.", { fossilComments: 1 }],
  [
    "porting reference with a line range",
    "/// Port of `src/scope-amendment.ts:296-333`.",
    { fossilComments: 1 },
  ],
] as const;

test("Rust source ratchets distinguish comments, attributes and literals with LF and CRLF", (t) => {
  const cratesDir = mkdtempSync(join(tmpdir(), "rust-source-ratchets-"));

  t.after(() => rmSync(cratesDir, { recursive: true, force: true }));

  const file = join(cratesDir, "fixture.rs");
  const emptyBudget = {
    allowTooManyArgs: 0,
    allowUnnecessaryCast: 0,
    allowTypeComplexity: 0,
    rustfmtSkip: 0,
    fossilComments: 0,
  };
  for (const [name, text, findings] of cases) {
    const counts = { ...emptyBudget, ...findings };
    for (const newline of ["\n", "\r\n"]) {
      writeFileSync(file, text.replaceAll("\n", newline));
      assert.deepEqual(
        checkRustSourceBudget(cratesDir, counts, false),
        { counts, over: false, under: false },
        name,
      );
    }
  }
});

test("the shipped graph rules find test crates and test features", () => {
  const root = "(/workspace/crates/x)";
  const cases = [
    [`foreman-cli v1.2.3 ${root}|default`, []],
    ["tokio v1.0.0|default,rt,test-util", []],
    [`foreman-ipc v1.2.3 ${root}|async-server,default (*)`, []],
    [`foreman-e2e v1.2.3 ${root}|`, [0]],
    [`foreman-test-support v1.2.3 ${root}|default`, [0]],
    [`foremand v1.2.3 ${root}|default,test-support`, [1]],
    [`foreman-store v1.2.3 ${root}|test-support (*)`, [1]],
    [`foreman-cli v1.2.3 ${root}|test-support,zeta`, [1]],
  ] as const;
  for (const [line, expected] of cases)
    assert.deepEqual(
      shippedGraphRules.flatMap(([, rule], i) => (rule.test(line) ? [i] : [])),
      expected,
      line,
    );
});
