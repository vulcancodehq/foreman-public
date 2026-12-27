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

function testFn(
  lines: number,
  {
    attributes = "#[test]",
    signature = "fn fixture()",
    body = "",
  }: { attributes?: string; signature?: string; body?: string } = {},
): string {
  const filler = lines - body.split("\n").length - 2;

  return `${attributes}\n${signature} {\n${body}\n${"    step();\n".repeat(filler)}}\n`;
}

function sizeCases(name: string, parts?: Parameters<typeof testFn>[1]) {
  return [
    [`199 lines: ${name}`, testFn(199, parts), {}],
    [`200 lines: ${name}`, testFn(200, parts), { oversizedTestFns: 1 }],
  ] as const;
}

const attributeStack = `#[test]
#[ignore = "fn ignored() {"]
/// A doc comment with a { brace
#[cfg(any(unix, windows))]
#[allow(clippy::fixture, reason = "]")]`;
const lexicalTraps = [
  ["multiline raw strings", '    let _ = r#"\n{ " {\n\n}\n{\n"#;'],
  ["raw strings without hashes", '    let _ = r"\\"; let _ = r"{\n{";'],
  ["raw strings with more hashes", '    let _ = r##"\n"# {\n"##;'],
  ["raw byte and C strings", '    let _ = (br#"\n}"#, cr#"\n}"#);'],
  ["multiline strings", '    let _ = ("\\" {\n{", b"}\n}}");'],
  ["nested block comments", "/* outer /* { inner\n } */ still {\n comment */"],
  ["comment openers in literals", '    let _ = "/*"; // /* {\n    let _ = 1;'],
  [
    "char literals",
    String.raw`    let _ = ['{', '{', '\'', '\\', '"', '\u{7b}']; let _ = [b'}', b'\''];`,
  ],
  [
    "lifetimes",
    "    fn f<'a,'b>(_: &'a str, _: &'static str) where for<'c> &'c u8: Copy {}",
  ],
] as const;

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
  ...sizeCases("plain test"),
  ...sizeCases("stacked attributes", { attributes: attributeStack }),
  ...lexicalTraps.flatMap(([name, body]) => sizeCases(name, { body })),
  ...[
    "#[tokio::test]",
    '#[tokio::test(flavor = "multi_thread")]',
    "#[::custom::nested::test]",
    "#[test]\n#[tokio::test]",
    "#[r#test]",
    "#[::tokio::r#test]",
    '#[tokio::test { flavor = "multi_thread" }]',
    '#[tokio::test[flavor = "multi_thread"]]',
  ].flatMap((attributes) =>
    sizeCases(attributes, { attributes, signature: "async fn fixture()" }),
  ),
  ...[
    "pub(crate) async unsafe fn fixture()",
    'pub extern "C" fn fixture()',
    "fn fixture<T>() -> Result<(), Box<dyn Fn() -> T>>\nwhere\n    T: Copy,\n",
    "fn fixture<const N: usize>() -> Size<{ N }>\nwhere\n    [(); { N + 1 }]: Sized,\n",
    "pub fn fixture()",
    "pub(crate)fn fixture()",
    "pub(in crate::tests)async fn fixture()",
    'extern"C"fn fixture()',
    "fn fixture() -> !",
    "fn fixture() -> unit!{}",
    "fn fixture() -> crate::types::unit ! {\n{ nested }\n}",
    "fn fixture() -> Result<unit!{}, unit![]>",
    "fn fixture() where unit!{}: Copy, unit!(): Copy",
  ].flatMap((signature) => sizeCases(signature, { signature })),
  ["identifier ending in pub", testFn(200, { signature: "public fn f()" }), {}],
  [
    "inline module of small tests",
    `#[cfg(test)]\nmod tests {\n${testFn(35).repeat(10)}}\n`,
    {},
  ],
  ["function without a test attribute", testFn(200, { attributes: "" }), {}],
  [
    "test attribute on another item",
    `#[test]\nmod fixture {}\n${testFn(200, { attributes: "#![test]" })}`,
    {},
  ],
  [
    "test attribute on a declaration without a body",
    `trait T {\n#[test]\nfn declared(_: [u8; 2]);\n${testFn(200, { attributes: "" })}}\n`,
    {},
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
    oversizedTestFns: 0,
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

test("the oversized test ratchet reports growth and drift", (t) => {
  const cratesDir = mkdtempSync(join(tmpdir(), "rust-source-ratchets-"));

  t.after(() => rmSync(cratesDir, { recursive: true, force: true }));

  writeFileSync(
    join(cratesDir, "fixture.rs"),
    `${testFn(199)}${testFn(200, { signature: "fn too_long()" })}`,
  );
  const errors = t.mock.method(console, "error", () => {});
  const budget = {
    allowTooManyArgs: 0,
    allowUnnecessaryCast: 0,
    allowTypeComplexity: 0,
    rustfmtSkip: 0,
    fossilComments: 0,
    oversizedTestFns: 0,
  };
  const counts = { ...budget, oversizedTestFns: 1 };

  assert.deepEqual(checkRustSourceBudget(cratesDir, budget, false), {
    counts,
    over: true,
    under: false,
  });
  assert.match(
    String(errors.mock.calls[0]?.arguments),
    /crates\/fixture\.rs:202 too_long \(200-line body/,
  );
  assert.deepEqual(
    checkRustSourceBudget(cratesDir, { ...budget, oversizedTestFns: 2 }, false),
    { counts, over: false, under: true },
  );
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
