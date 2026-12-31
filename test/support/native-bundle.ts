import assert from "node:assert/strict";
import { chmodSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import type { ReleaseTarget } from "../../scripts/packaging/homebrew.ts";
import type { NativeBundleManifest } from "../../scripts/packaging/native-bundle.ts";
import {
  NATIVE_BINARIES,
  ROOT_HELPERS,
  type StageNativeBundleOptions,
} from "../../scripts/packaging/native-release.ts";
import {
  sha256,
  type ReviewedNotices,
} from "../../scripts/packaging/reviewed-notices.ts";
import {
  renderThirdPartyNotices,
  type NoticesInput,
} from "../../scripts/packaging/third-party-notices.ts";

export interface FixtureCrate {
  name: string;
  version?: string;
  license?: string;
  licenseFile?: string;
  features?: string;
  authors?: string[];
  repository?: string;
  files?: Record<string, string>;
}

const SOURCE = "registry+https://example.test/index";

/** Reads a complete license text that the repository pins. */
export function upstreamText(path: string): string {
  return readFileSync(
    join(import.meta.dirname, "../../packaging/notices/upstream", path),
    "utf8",
  ).trimEnd();
}

const MIT = upstreamText("nugine-simd/LICENSE").replace(
  /^[^]*(?=Permission is)/,
  "",
);

export const TERMS = {
  MIT,
  MIT_0: MIT.replace(/, subject to[^]*?(?=\n\nTHE SOFTWARE)/, "."),
  BSD: `Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of Example Inc. nor the names of its contributors may be
   used to endorse or promote products derived from this software without
   specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL EXAMPLE INC. BE LIABLE FOR ANY DIRECT, INDIRECT,
INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE
OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF
ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`,
  ISC: `Permission to use, copy, modify, and/or distribute this software for any
purpose with or without fee is hereby granted, provided that the above
copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY
SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION
OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN
CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.`,
  Apache: upstreamText("rust-1.100.1/backtrace-LICENSE-APACHE"),
} as const;

/** Names of binaries, crates, scripts and features that only tests may use. */
export const TEST_ONLY_RE =
  /foreman-(?:e2e|bench|test-support)|macos-e2e|test-support/;

const TEST_BINARIES = [
  "foreman-e2e-brokerd",
  "foreman-e2e-foreman",
  "foreman-e2e-foremand",
  "foreman-e2e-pair",
];

/** One package of `cargo metadata --no-deps`. */
export const program = (name: string, ...binaries: string[]) => ({
  name,
  targets: [
    { name: name.replaceAll("-", "_"), kind: ["lib"] },
    ...binaries.map((binary) => ({ name: binary, kind: ["bin"] })),
  ],
});

/** Every kind of workspace package, with all released programs. */
export const workspace = [
  program("foreman-git"),
  program("foreman-cli", "foreman"),
  program("pair-cli", "pair"),
  ...NATIVE_BINARIES.filter((name) => !["foreman", "pair"].includes(name)).map(
    (name) => program(name, name),
  ),
  ...ROOT_HELPERS.map((name) => program(name, name)),
  program("foreman-e2e", "foreman-e2e-pair"),
  program("foreman-bench", "foreman-bench"),
];

/** Accepts exactly the production programs and no test-only path. */
export function assertProductionBundle(
  manifest: NativeBundleManifest,
  entries: readonly string[],
): void {
  const programs = Object.entries(manifest.files)
    .filter(([, { mode }]) => (mode & 0o111) !== 0)
    .map(([path]) => path);
  assert.deepEqual(
    programs.sort(),
    [
      ...NATIVE_BINARIES.map((name) => `bin/${name}`),
      ...ROOT_HELPERS.map((name) => `share/foreman/libexec/${name}`),
    ].sort(),
  );
  const paths = [...Object.keys(manifest.files), ...entries];
  assert.deepEqual(
    paths.filter((path) => TEST_ONLY_RE.test(path)),
    [],
  );
}

export function createFakeBinaries(dir: string): void {
  mkdirSync(dir, { recursive: true });
  for (const name of [...NATIVE_BINARIES, ...ROOT_HELPERS, ...TEST_BINARIES]) {
    const filePath = join(dir, name);
    writeFileSync(filePath, `#!/bin/sh\necho "${name} 1.2.3"\n`, {
      mode: 0o755,
    });
    chmodSync(filePath, 0o755);
  }
}

export function lockedCrate({ name, version = "1.0.0" }: FixtureCrate) {
  return { name, version, checksum: sha256(`${name} ${version}`) };
}

export function crateDirectory(root: string, crate: FixtureCrate): string {
  return join(root, "registry", `${crate.name}-${crate.version ?? "1.0.0"}`);
}

export function reviewedNotices(
  overrides: Partial<ReviewedNotices> = {},
): ReviewedNotices {
  return {
    upstreamLicenses: [],
    sourceNotices: [],
    licenseFiles: [],
    rustLibrary: {
      channel: "1.90.0",
      copyrightLibrarySha256: "0".repeat(64),
      components: [
        {
          name: "rust-std",
          version: "1.90.0",
          license: "MIT",
          files: [
            {
              url: "https://example.test/LICENSE-MIT",
              text: `Copyright (c) Rust\n${TERMS.MIT}`,
            },
          ],
        },
      ],
    },
    ...overrides,
  };
}

function writeCrate(root: string, crate: FixtureCrate) {
  const { name, version = "1.0.0" } = crate;
  const directory = crateDirectory(root, crate);
  mkdirSync(directory, { recursive: true });
  for (const [path, text] of Object.entries(crate.files ?? {})) {
    mkdirSync(dirname(join(directory, path)), { recursive: true });
    writeFileSync(join(directory, path), text);
  }

  return {
    id: `${SOURCE}#${name}@${version}`,
    name,
    version,
    source: SOURCE,
    license: crate.license ?? null,
    license_file: crate.licenseFile ?? null,
    authors: crate.authors ?? [],
    repository: crate.repository ?? null,
    manifest_path: join(directory, "Cargo.toml"),
  };
}

export function noticesInput(
  root: string,
  crates: readonly FixtureCrate[],
  workspaceVersion = "1.2.3",
): NoticesInput {
  const workspace = {
    id: `path+file:///workspace/crates/foremand#${workspaceVersion}`,
    name: "foremand",
    version: workspaceVersion,
  };

  return {
    target: "aarch64-apple-darwin",
    toolchain: "1.90.0",
    reviewed: reviewedNotices(),
    lock: [
      `[[package]]\nname = "foremand"\nversion = "${workspaceVersion}"`,
      ...crates
        .map(lockedCrate)
        .map(
          ({ name, version, checksum }) =>
            `[[package]]\nname = "${name}"\nversion = "${version}"\nsource = "${SOURCE}"\nchecksum = "${checksum}"`,
        ),
    ].join("\n\n"),
    tree: [
      `foremand v${workspaceVersion} (/workspace/crates/foremand)|default`,
      ...crates.map(
        ({ name, version = "1.0.0", features = "" }) =>
          `${name} v${version}|${features}`,
      ),
      "",
    ].join("\n"),
    metadata: {
      packages: [workspace, ...crates.map((crate) => writeCrate(root, crate))],
      workspace_members: [workspace.id],
    },
  };
}

export const sqliteCrate: FixtureCrate = {
  name: "libsqlite3-sys",
  version: "0.40.0",
  license: "MIT",
  features: "bundled,cc",
  files: {
    LICENSE: `Copyright (c) 2014 The rusqlite developers\n${TERMS.MIT}\n`,
    "sqlite3/sqlite3.c": '/* */\n#define SQLITE_VERSION        "3.54.1"\n',
  },
};

/** Options for a bundle of fake binaries with synthetic notices. */
export function bundleOptions(
  root: string,
  target: ReleaseTarget,
): StageNativeBundleOptions {
  const targetDir = join(root, "release");
  createFakeBinaries(targetDir);
  const input = noticesInput(root, [
    { name: "alpha", license: "ISC", files: { LICENSE: `${TERMS.ISC}\n` } },
    sqliteCrate,
  ]);
  const { content, inventory } = renderThirdPartyNotices({ ...input, target });
  const noticesPath = join(root, `${target}.md`);
  writeFileSync(noticesPath, content);

  return {
    repoRoot: resolve(import.meta.dirname, "../.."),
    targetDir,
    version: "1.2.3",
    target,
    noticesPath,
    expectedNoticesSha256: inventory.noticesSha256,
    outDir: join(root, "out"),
  };
}
