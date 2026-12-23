import assert from "node:assert/strict";
import {
  appendFileSync,
  cpSync,
  mkdtempSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { after, test } from "node:test";
import { readDependencyPins } from "../scripts/packaging/notices-inventory.ts";
import {
  loadReviewedNotices,
  sha256,
  type ReviewedNotices,
  type SourceNotice,
} from "../scripts/packaging/reviewed-notices.ts";
import {
  APPROVED_LICENSES,
  recognizedLicenses,
  selectLicenses,
} from "../scripts/packaging/spdx.ts";
import {
  renderThirdPartyNotices,
  type NoticesInput,
} from "../scripts/packaging/third-party-notices.ts";
import {
  TERMS,
  crateDirectory,
  lockedCrate,
  noticesInput,
  reviewedNotices,
  sqliteCrate,
  upstreamText,
  type FixtureCrate,
} from "./support/native-bundle.ts";

const REPO_ROOT = resolve(import.meta.dirname, "..");
const work = realpathSync(mkdtempSync(join(tmpdir(), "foreman-notices-")));

after(() => rmSync(work, { recursive: true, force: true }));

function scratch(): string {
  return mkdtempSync(join(work, "case-"));
}

function render(
  crates: readonly FixtureCrate[],
  reviewed: Partial<ReviewedNotices> = {},
): string {
  return renderThirdPartyNotices({
    ...noticesInput(scratch(), crates),
    reviewed: reviewedNotices(reviewed),
  }).content;
}

test("SPDX expressions are approved under boolean logic", () => {
  for (const [expression, selected] of [
    ["MIT", ["MIT"]],
    ["MIT/Apache-2.0", ["MIT"]],
    ["Apache-2.0 / MIT", ["Apache-2.0"]],
    ["GPL-3.0-only OR MIT", ["MIT"]],
    ["(MIT OR Apache-2.0) AND Unicode-3.0", ["MIT", "Unicode-3.0"]],
    ["GPL-3.0-only AND MIT OR ISC", ["ISC"]],
    [
      "Apache-2.0 WITH LLVM-exception OR MIT",
      ["Apache-2.0 WITH LLVM-exception"],
    ],
    ["MIT WITH LLVM-exception", undefined],
    ["MPL-2.0", undefined],
    ["UNKNOWN-1.0", undefined],
    ["MIT AND LGPL-2.1", undefined],
    ["GPL-3.0-only OR AGPL-3.0", undefined],
  ] as const)
    assert.deepEqual(
      selectLicenses(expression, APPROVED_LICENSES),
      selected,
      expression,
    );
  for (const expression of [
    "",
    "MIT OR",
    "MIT or Apache-2.0",
    "(MIT",
    "MIT)",
    "MIT Apache-2.0",
    "AND",
  ])
    assert.throws(
      () => selectLicenses(expression, APPROVED_LICENSES),
      /SPDX expression/,
      expression,
    );
});

test("license texts are recognized by their complete terms", () => {
  for (const [text, licenses] of [
    [TERMS.MIT, ["MIT"]],
    [TERMS.MIT_0, ["MIT-0"]],
    [TERMS.ISC.replace(/^/gm, "// "), ["ISC"]],
    [upstreamText("rust-1.100.1/adler2-2.0.1/LICENSE-0BSD"), ["0BSD"]],
    [TERMS.BSD, ["BSD-3-Clause"]],
    [TERMS.BSD.replace(/3\. [^]*?\n\n/, ""), ["BSD-2-Clause"]],
    [TERMS.Apache, ["Apache-2.0"]],
    [
      upstreamText("rust-1.100.1/compiler-builtins-LICENSE.txt"),
      ["Apache-2.0", "Apache-2.0 WITH LLVM-exception", "MIT"],
    ],
    [upstreamText("rust-1.100.1/Unicode-3.0.txt"), ["Unicode-3.0"]],
    [upstreamText("rust-1.100.1/memchr-2.8.3/UNLICENSE"), ["Unlicense"]],
    [upstreamText("rust-1.100.1/miniz_oxide-0.9.1/LICENSE-ZLIB.md"), ["Zlib"]],
    ["MIT OR Apache-2.0", []],
    ["../../LICENSE-MIT", []],
    ["Licensed under the Apache License, Version 2.0", []],
  ] as const)
    assert.deepEqual(recognizedLicenses(text), licenses, text);
});

test("a license text that lacks any of its paragraphs is not recognized", () => {
  const nugine = upstreamText("nugine-simd/LICENSE");
  const apollo = upstreamText("apollo-rs/LICENSE-APACHE");
  for (const truncated of [
    nugine.slice(0, nugine.indexOf("THE SOFTWARE IS PROVIDED")),
    apollo.replace(/1\. Definitions\.[^]*(?=9\. Accepting)/, ""),
    TERMS.MIT_0.slice(0, TERMS.MIT_0.indexOf("THE SOFTWARE IS PROVIDED")),
  ])
    assert.deepEqual(recognizedLicenses(truncated), [], truncated);

  const [body = ""] =
    /1\. Definitions\.[^]*(?=END OF TERMS)/.exec(apollo) ?? [];
  for (const [text, license] of [
    [TERMS.MIT, "MIT"],
    [TERMS.MIT_0, "MIT-0"],
    [TERMS.ISC, "ISC"],
    [TERMS.BSD, "BSD-3-Clause"],
    [apollo, "Apache-2.0"],
  ] as const) {
    const paragraphs = (license === "Apache-2.0" ? body : text)
      .split(/\n\s*\n/)
      .filter((paragraph) => paragraph.trim());
    assert.ok(paragraphs.length > 1 && recognizedLicenses(text).length === 1);
    for (const paragraph of paragraphs)
      assert.ok(
        !recognizedLicenses(text.replace(paragraph, "")).includes(license),
        `${license} without: ${paragraph}`,
      );
  }
});

const crates: FixtureCrate[] = [
  {
    name: "nested",
    license: "Apache-2.0 AND ISC",
    authors: ["Ada <ada@example.test>"],
    repository: "https://example.test/nested",
    files: {
      LICENSE: `${TERMS.Apache}\n`.replaceAll("\n", "\r\n"),
      NOTICE: "Nested notice\n```\nquoted\n```\n",
      "src/polyfill/cell/LICENSE-ISC": `Copyright 2021 Cell\n${TERMS.ISC}\n`,
      "src/a/b/c/LICENSE": "too deep\n",
      "tests/LICENSE": "test only\n",
    },
  },
  {
    name: "alpha",
    license: "MIT/Apache-2.0",
    files: {
      COPYING: "Dual licensed\n",
      "LICENSE-APACHE": `${TERMS.Apache}\n`,
      "LICENSE-MIT": `Copyright (c) 2020 Alpha\n\n${TERMS.MIT}\n`,
    },
  },
  sqliteCrate,
];

test("notices carry every shipped license text once, in a stable order", () => {
  const root = scratch();
  const input = noticesInput(root, crates);
  const devOnly = noticesInput(root, [...crates, { name: "wiremock" }]);
  const { content } = renderThirdPartyNotices({
    ...input,
    metadata: devOnly.metadata,
  });
  assert.equal(
    renderThirdPartyNotices(noticesInput(root, crates.toReversed())).content,
    content,
  );
  assert.deepEqual(
    [...content.matchAll(/^### (\S+@\S+)$/gm)].map(([, crate]) => crate),
    ["rust-std@1.90.0", "alpha@1.0.0", "libsqlite3-sys@0.40.0", "nested@1.0.0"],
  );
  for (const absent of [root, "wiremock", "too deep", "test only", "\r"])
    assert.ok(!content.includes(absent), absent);
  assert.equal(content.split(TERMS.Apache).length, 2);
  for (const present of [
    "### SQLite 3.54.1",
    "Compiled by: libsqlite3-sys@0.40.0",
    "Toolchain: 1.90.0",
    "Third-Party Crates: 3",
    "Bundled C Libraries: 1",
    "- Authors: Ada <ada@example.test>",
    "- Repository: https://example.test/nested",
    "- Copyright: Copyright (c) 2020 Alpha",
    "- Copyright: Copyright 2021 Cell",
    "````text\nNested notice\n```\nquoted\n```\n````",
    "Dual licensed",
  ])
    assert.ok(content.includes(present), present);
  assert.ok(!content.includes("- Copyright: Copyright [yyyy]"));
});

test("notices refuse crates whose license terms cannot be reproduced", () => {
  const files = { LICENSE: `${TERMS.MIT}\n` };
  const cases: [Partial<FixtureCrate>, RegExp][] = [
    [{ files }, /declares no license/],
    [{ files, license: "GPL-3.0-only" }, /unapproved license/],
    [{ files, license: "MIT AND MPL-2.0" }, /unapproved license/],
    [{ files, license: "MIT AND ISC" }, /lacks the full license text/],
    [
      {
        license: "MIT AND ISC",
        files: { ...files, "LICENSE-ISC": TERMS.ISC.slice(0, -40) },
      },
      /lacks the full license text for MIT AND ISC/,
    ],
    [{ license: "MIT" }, /lacks the full license text/],
    [
      { license: "MIT", files: { "LICENSE-MIT": "../../LICENSE-MIT" } },
      /lacks the full license text/,
    ],
    [
      { license: "MIT", files: { NOTICE: "MIT" } },
      /lacks the full license text/,
    ],
    [
      { license: "MIT", files: { "src/vendored/LICENSE": TERMS.MIT } },
      /only for the code it vendors/,
    ],
    [{ license: "MIT", files: { LICENSE: " \n" } }, /Empty file/],
    [{ files, licenseFile: "LICENSE" }, /LICENSE, which is not reviewed/],
    [{ license: "MIT", licenseFile: "TERMS" }, /Expected a regular file/],
    [{ license: "MIT", licenseFile: "../TERMS" }, /Path escapes/],
    [
      {
        license: "MIT",
        licenseFile: "Cargo.toml",
        files: { ...files, "Cargo.toml": "[package]\n" },
      },
      /Cargo\.toml, which is not a license text/,
    ],
    [{ ...sqliteCrate, files }, /Expected a regular file.*sqlite3\.c/],
    [
      { ...sqliteCrate, files: { ...files, "sqlite3/sqlite3.c": "/* */\n" } },
      /No SQLite version/,
    ],
  ];
  for (const [crate, error] of cases)
    assert.throws(() => render([{ name: "crate", ...crate }]), error);
});

test("notices refuse symlinked and absolute license files", () => {
  for (const [link, declared] of [
    ["TERMS", { licenseFile: "TERMS" }],
    ["LICENSE", {}],
  ] as const) {
    const root = scratch();
    const crate = { name: "linked", license: "MIT", ...declared };
    const input = noticesInput(root, [crate]);
    writeFileSync(join(root, "outside"), TERMS.MIT);
    symlinkSync(join(root, "outside"), join(crateDirectory(root, crate), link));
    assert.throws(
      () => renderThirdPartyNotices(input),
      /Expected a regular file/,
    );
  }
  const root = scratch();
  const crate = { name: "absolute", files: { LICENSE: TERMS.MIT } };
  const licenseFile = join(crateDirectory(root, crate), "LICENSE");
  const input = noticesInput(root, [{ ...crate, license: "MIT", licenseFile }]);
  assert.throws(() => renderThirdPartyNotices(input), /absolute license_file/);
});

test("a reviewed upstream license replaces one that the crate omits", () => {
  const commit = "a".repeat(40);
  const crate = {
    name: "bare",
    license: "MIT",
    files: {
      "LICENSE-MIT": "../../LICENSE-MIT",
      ".cargo_vcs_info.json": JSON.stringify({ git: { sha1: commit } }),
    },
  };
  const url = "https://example.test/bare/LICENSE-MIT";
  const text = `Copyright (c) 2021 Bare\n${TERMS.MIT}`;
  const entry = { ...lockedCrate(crate), commit, files: [{ url, text }] };
  const content = render([crate], { upstreamLicenses: [entry] });
  assert.ok(content.includes(`- Upstream file: \`${url}\``));
  assert.ok(content.includes("- Copyright: Copyright (c) 2021 Bare"));
  assert.ok(!content.includes("../../LICENSE-MIT"));
  for (const [change, error] of [
    [{ version: "1.0.1" }, /differs from the reviewed 1\.0\.1/],
    [{ checksum: "0".repeat(64) }, /differs from the reviewed/],
    [{ commit: "b".repeat(40) }, /unreviewed commit/],
  ] as const)
    assert.throws(
      () => render([crate], { upstreamLicenses: [{ ...entry, ...change }] }),
      error,
    );
});

test("reviewed source headers and license files are bound to their content", () => {
  const source = `// Copyright 2018 Header\n// ${TERMS.ISC.replaceAll("\n", "\n// ")}\n\nfn main() {}\n`;
  const crate = {
    name: "ring",
    license: "MIT",
    files: { LICENSE: TERMS.MIT, "src/debug.rs": source },
  };
  const pinned = { path: "src/debug.rs", sha256: sha256(source) };
  const lastLine = source.split("\n").indexOf("fn main() {}") - 1;
  const file = { ...pinned, firstLine: 1, lastLine };
  const entry = { ...lockedCrate(crate), files: [file] };
  const content = render([crate], { sourceNotices: [entry] });
  assert.ok(
    content.includes(`- Source header: \`src/debug.rs:1-${lastLine}\``),
  );
  assert.ok(content.includes("- Copyright: Copyright 2018 Header"));
  assert.ok(!content.includes("fn main"));
  for (const [change, error] of [
    [{ version: "1.0.1" }, /differs from the reviewed/],
    [
      { files: [{ ...file, sha256: "0".repeat(64) }] },
      /differs from its reviewed SHA-256/,
    ],
  ] satisfies [Partial<SourceNotice>, RegExp][])
    assert.throws(
      () => render([crate], { sourceNotices: [{ ...entry, ...change }] }),
      error,
    );

  const custom = {
    name: "custom",
    licenseFile: "TERMS",
    files: { TERMS: "Custom terms" },
  };
  const approval = {
    ...lockedCrate(custom),
    path: "TERMS",
    sha256: sha256("Custom terms"),
  };
  assert.match(
    render([custom], { licenseFiles: [approval] }),
    /- File: `TERMS`/,
  );
  assert.throws(
    () =>
      render([custom], {
        licenseFiles: [{ ...approval, sha256: "0".repeat(64) }],
      }),
    /differs from its reviewed SHA-256/,
  );
});

test("the checked-in reviewed notices refuse a changed text", () => {
  const directory = join(scratch(), "notices");
  cpSync(join(REPO_ROOT, "packaging/notices"), directory, { recursive: true });
  const { channel } = loadReviewedNotices(directory).rustLibrary;
  assert.equal(channel, readDependencyPins(REPO_ROOT).toolchainChannel);
  appendFileSync(join(directory, "upstream/nugine-simd/LICENSE"), "changed\n");
  assert.throws(
    () => loadReviewedNotices(directory),
    /nugine-simd\/LICENSE differs from its reviewed SHA-256/,
  );
});

test("notices refuse unresolved crates and an unreviewed toolchain", () => {
  const input = noticesInput(scratch(), crates);
  const twice = noticesInput(scratch(), [...crates, ...crates]);
  const cases: [Partial<NoticesInput>, RegExp][] = [
    [
      { tree: `${input.tree}ghost v1.0.0|\n` },
      /uniquely resolve ghost 1\.0\.0/,
    ],
    [{ metadata: twice.metadata }, /uniquely resolve alpha 1\.0\.0/],
    [{ tree: `${input.tree}not a crate\n` }, /Unrecognized cargo tree line/],
    [{ tree: "" }, /do not list every crate/],
    [{ lock: "" }, /no checksum for alpha@1\.0\.0/],
    [{ toolchain: "1.91.0" }, /cover another toolchain/],
  ];
  for (const [changed, error] of cases)
    assert.throws(
      () => renderThirdPartyNotices({ ...input, ...changed }),
      error,
    );
});
