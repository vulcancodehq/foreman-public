import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { lstatSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";

export const RELEASE_TARGETS = [
  "aarch64-apple-darwin",
  "x86_64-unknown-linux-gnu",
  "aarch64-unknown-linux-gnu",
] as const;

export type ReleaseTarget = (typeof RELEASE_TARGETS)[number];

export const DEFAULT_REPO = "vulcancodehq/foreman";

export const SEMVER_RE = /^\d+\.\d+\.\d+$/;
export const SHA256_RE = /^[0-9a-f]{64}$/;
const REPO_RE = /^[A-Za-z0-9][A-Za-z0-9-]*\/(?![.]{1,2}$)[A-Za-z0-9._-]+$/;

export interface RenderHomebrewFormulaOptions {
  templatePath: string;
  version: string;
  checksums: Record<ReleaseTarget, string>;
  repo?: string;
}

export function sha256File(filePath: string): string {
  return createHash("sha256").update(readFileSync(filePath)).digest("hex");
}

export function assertReleaseTarget(value: string): ReleaseTarget {
  const found = RELEASE_TARGETS.find((candidate) => candidate === value);
  assert.ok(found, `Unsupported release target: ${value}`);

  return found;
}

export function renderHomebrewFormula(
  options: RenderHomebrewFormulaOptions,
): string {
  const { templatePath, version, checksums, repo = DEFAULT_REPO } = options;
  assert.match(version, SEMVER_RE, `Invalid semver: ${version}`);
  assert.match(repo, REPO_RE, `Invalid repository: ${repo}`);
  for (const target of RELEASE_TARGETS) {
    const digest = checksums[target];
    assert.ok(
      typeof digest === "string" && SHA256_RE.test(digest),
      `Invalid SHA-256 checksum for ${target}: ${String(digest)}`,
    );
  }
  const template = readFileSync(templatePath, "utf8");
  const replacements: Record<string, string> = {
    "{{VERSION}}": version,
    "{{REPO}}": repo,
    "{{SHA256_AARCH64_APPLE_DARWIN}}": checksums["aarch64-apple-darwin"],
    "{{SHA256_X86_64_UNKNOWN_LINUX_GNU}}":
      checksums["x86_64-unknown-linux-gnu"],
    "{{SHA256_AARCH64_UNKNOWN_LINUX_GNU}}":
      checksums["aarch64-unknown-linux-gnu"],
  };
  let rendered = template;
  for (const [placeholder, value] of Object.entries(replacements)) {
    rendered = rendered.replaceAll(placeholder, value);
  }
  const unexpanded = rendered.match(/\{\{[^}]*\}\}/g);
  assert.equal(
    unexpanded,
    null,
    `Unexpanded placeholders in formula: ${unexpanded?.join(", ") ?? ""}`,
  );

  return rendered;
}

export function writeSha256Sums(
  files: readonly string[],
  outPath: string,
): string {
  assert.ok(files.length > 0, "Expected at least one file for SHA256SUMS");
  const sorted = [...files].sort((a, b) =>
    basename(a).localeCompare(basename(b)),
  );
  const seen = new Set<string>();
  const lines: string[] = [];
  for (const file of sorted) {
    const name = basename(file);
    assert.ok(!seen.has(name), `Duplicate filename in SHA256SUMS: ${name}`);
    seen.add(name);
    const stat = lstatSync(file);
    assert.ok(stat.isFile(), `Expected regular file for SHA256SUMS: ${file}`);
    lines.push(`${sha256File(file)}  ${name}`);
  }
  const content = `${lines.join("\n")}\n`;
  mkdirSync(dirname(outPath), { recursive: true });
  writeFileSync(outPath, content);

  return content;
}

function readTargetChecksum(
  checksumsDir: string,
  version: string,
  target: ReleaseTarget,
): string {
  const tarballName = `foreman-${version}-${target}.tar.gz`;
  const checksumPath = join(checksumsDir, `${tarballName}.sha256`);
  const stat = lstatSync(checksumPath);
  assert.ok(stat.isFile(), `Expected regular checksum file: ${checksumPath}`);
  const line = readFileSync(checksumPath, "utf8").trim();
  const match = /^([0-9a-f]{64})  (.+)$/.exec(line);
  assert.ok(
    match?.[1] && match[2] === tarballName,
    `Invalid checksum file for ${tarballName}`,
  );

  return match[1];
}

export function readTargetChecksums(
  checksumsDir: string,
  version: string,
): Record<ReleaseTarget, string> {
  assert.match(version, SEMVER_RE, `Invalid semver: ${version}`);

  return {
    "aarch64-apple-darwin": readTargetChecksum(
      checksumsDir,
      version,
      "aarch64-apple-darwin",
    ),
    "x86_64-unknown-linux-gnu": readTargetChecksum(
      checksumsDir,
      version,
      "x86_64-unknown-linux-gnu",
    ),
    "aarch64-unknown-linux-gnu": readTargetChecksum(
      checksumsDir,
      version,
      "aarch64-unknown-linux-gnu",
    ),
  };
}
