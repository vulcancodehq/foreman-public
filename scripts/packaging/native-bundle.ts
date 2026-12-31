import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  lstatSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import {
  RELEASE_TARGETS,
  SEMVER_RE,
  sha256File,
  type ReleaseTarget,
} from "./homebrew.ts";
import { validateThirdPartyNotices } from "./notices-document.ts";
import { reviewedNoticesSha256 } from "./notices-inventory.ts";
import { decodeUtf8, readContained, sha256 } from "./reviewed-notices.ts";

export interface ManifestFileEntry {
  sha256: string;
  mode: number;
}

export interface NativeBundleManifest {
  format: 1;
  kind: "foreman-native-bundle";
  version: string;
  target: ReleaseTarget;
  files: Record<string, ManifestFileEntry>;
}

export interface ExpectedNotices {
  repoRoot: string;
  target: ReleaseTarget;
  /** Defaults to the packages that this checkout ships. */
  packages?: readonly string[];
  expectedNoticesSha256?: string;
}

export const NOTICES_PATH = "share/foreman/THIRD_PARTY_NOTICES.md";
const MANIFEST = "NATIVE-MANIFEST.json";

export function listRegularFiles(directory: string, prefix = ""): string[] {
  const entries = readdirSync(join(directory, prefix), {
    withFileTypes: true,
  }).sort((a, b) => a.name.localeCompare(b.name));
  const out: string[] = [];
  for (const entry of entries) {
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isSymbolicLink() || (!entry.isDirectory() && !entry.isFile())) {
      throw new Error(`Non-regular file refused in bundle: ${rel}`);
    }
    if (entry.isDirectory()) {
      out.push(...listRegularFiles(directory, rel));
    } else {
      out.push(rel);
    }
  }

  return out;
}

/** Describes every file of a bundle except the manifest itself. */
export function buildManifest(
  bundleDir: string,
  version: string,
  target: ReleaseTarget,
): NativeBundleManifest {
  const relFiles = listRegularFiles(bundleDir).filter(
    (rel) => rel !== MANIFEST,
  );
  const files: Record<string, ManifestFileEntry> = {};
  for (const rel of relFiles) {
    const abs = join(bundleDir, rel);
    files[rel] = {
      sha256: sha256File(abs),
      mode: lstatSync(abs).mode & 0o777,
    };
  }

  return {
    format: 1,
    kind: "foreman-native-bundle",
    version,
    target,
    files,
  };
}

/** Accepts only the reviewed notices for the bundle's target. */
export function assertStagedNotices(
  bundleDir: string,
  { repoRoot, target, packages, expectedNoticesSha256 }: ExpectedNotices,
): void {
  const content = readContained(realpathSync(bundleDir), NOTICES_PATH);
  validateThirdPartyNotices(decodeUtf8(content), target, packages);
  assert.equal(
    sha256(content),
    expectedNoticesSha256 ?? reviewedNoticesSha256(repoRoot, target),
    `Third-party notices for ${target} differ from the reviewed inventory`,
  );
}

/** Extracts a release archive and checks every file against its own manifest. */
export function verifyNativeBundle(
  archive: string,
  expected: ExpectedNotices,
): NativeBundleManifest {
  const { target } = expected;
  const name = basename(archive, ".tar.gz");
  const version = /^foreman-(\d+\.\d+\.\d+)-/.exec(name)?.[1];
  assert.ok(
    version && basename(archive) === `foreman-${version}-${target}.tar.gz`,
    `Unexpected archive name for ${target}: ${basename(archive)}`,
  );
  assert.equal(
    readFileSync(`${archive}.sha256`, "utf8"),
    `${sha256File(archive)}  ${basename(archive)}\n`,
    `Checksum mismatch for ${basename(archive)}`,
  );
  const root = realpathSync(
    mkdtempSync(join(tmpdir(), "foreman-native-verify-")),
  );
  try {
    execFileSync("tar", ["-xpzf", archive, "-C", root]);
    const bundleDir = join(root, name);
    assert.deepEqual(readdirSync(root), [name], "Unexpected archive layout");
    assert.ok(
      lstatSync(bundleDir).isDirectory(),
      `Expected a real directory in the archive: ${name}`,
    );
    const actual = buildManifest(bundleDir, version, target);
    const manifest: unknown = JSON.parse(
      decodeUtf8(readContained(bundleDir, MANIFEST)),
    );
    assert.deepEqual(
      actual,
      manifest,
      `${MANIFEST} does not match the archive`,
    );
    assert.equal(actual.files[NOTICES_PATH]?.mode, 0o644);
    assertStagedNotices(bundleDir, expected);

    return actual;
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

/** Verifies the archives of every release target in `directory`. */
export function verifyNativeRelease(
  directory: string,
  version: string,
  expected: {
    repoRoot: string;
    expectedNotices?: Partial<Record<ReleaseTarget, string>>;
  },
): string[] {
  assert.match(version, SEMVER_RE, `Invalid semver: ${version}`);

  return RELEASE_TARGETS.map((target) => {
    const archive = `foreman-${version}-${target}.tar.gz`;
    verifyNativeBundle(join(directory, archive), {
      repoRoot: expected.repoRoot,
      target,
      expectedNoticesSha256: expected.expectedNotices?.[target],
    });

    return archive;
  });
}
