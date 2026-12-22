import assert from "node:assert/strict";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const SEMVER_RE = /^\d+\.\d+\.\d+$/;
const SECTION_HEADER_RE = /^\[(?:\[[^[\]]+\]|[^[\]]+)\]\s*$/;

interface LineSpan {
  start: number;
  end: number;
}

function findSectionSpan(lines: readonly string[], header: string): LineSpan {
  const start = lines.findIndex((line) => line.trim() === header);
  assert.ok(start >= 0, `Missing ${header} section in Cargo.toml`);
  let end = lines.length;
  for (let i = start + 1; i < lines.length; i++) {
    const line = lines[i]?.trim() ?? "";
    if (SECTION_HEADER_RE.test(line)) {
      end = i;
      break;
    }
  }

  return { start: start + 1, end };
}

export function extractWorkspaceMembers(tomlText: string): string[] {
  const lines = tomlText.split("\n");
  const { start, end } = findSectionSpan(lines, "[workspace]");
  const body = lines.slice(start, end).join("\n");
  const match = /^members\s*=\s*\[([\s\S]*?)\]/m.exec(body);
  assert.ok(match?.[1], "Missing [workspace].members array in Cargo.toml");
  const members = [...match[1].matchAll(/"([^"]+)"/g)].map(
    (entry) => entry[1] ?? "",
  );
  assert.ok(members.length > 0, "[workspace].members must not be empty");

  return members;
}

export function extractMemberPackageName(memberToml: string): string {
  const lines = memberToml.split("\n");
  const { start, end } = findSectionSpan(lines, "[package]");
  let pkgName: string | undefined;
  let inheritsWorkspace = false;
  for (let i = start; i < end; i++) {
    const line = lines[i] ?? "";
    const nameMatch = /^name\s*=\s*"([^"]+)"\s*$/.exec(line);
    if (nameMatch?.[1]) {
      assert.ok(!pkgName, "Duplicate name field in [package]");
      pkgName = nameMatch[1];
    }
    if (
      /^version\.workspace\s*=\s*true\s*$/.test(line) ||
      /^version\s*=\s*\{\s*workspace\s*=\s*true\s*\}\s*$/.test(line)
    ) {
      inheritsWorkspace = true;
    }
  }
  assert.ok(pkgName, "Missing [package].name in workspace member Cargo.toml");
  assert.ok(
    inheritsWorkspace,
    `Workspace member ${pkgName} must inherit version.workspace = true`,
  );

  return pkgName;
}

export function updateCargoTomlVersion(
  tomlText: string,
  nextVersion: string,
): string {
  assert.match(nextVersion, SEMVER_RE, `Invalid semver: ${nextVersion}`);
  const lines = tomlText.split("\n");
  const { start, end } = findSectionSpan(lines, "[workspace.package]");
  let versionLine = -1;
  for (let i = start; i < end; i++) {
    const line = lines[i] ?? "";
    const match = /^version\s*=\s*"([^"]+)"\s*$/.exec(line);
    if (match) {
      assert.equal(
        versionLine,
        -1,
        "Duplicate version field in [workspace.package]",
      );
      assert.match(
        match[1] ?? "",
        SEMVER_RE,
        `Malformed [workspace.package] version: ${match[1] ?? ""}`,
      );
      versionLine = i;
    }
  }
  assert.ok(
    versionLine >= 0,
    "Missing [workspace.package] version in Cargo.toml",
  );
  lines[versionLine] = `version = "${nextVersion}"`;

  return lines.join("\n");
}

interface LockUpdateContext {
  memberSet: ReadonlySet<string>;
  nextVersion: string;
  matched: Set<string>;
}

function updatePackageBlock(block: string, ctx: LockUpdateContext): string {
  const nameMatch = /^name\s*=\s*"([^"]+)"\s*$/m.exec(block);
  const name = nameMatch?.[1];
  if (!name || !ctx.memberSet.has(name)) return block;
  if (/^source\s*=/m.test(block)) return block;
  assert.ok(
    !ctx.matched.has(name),
    `Duplicate local workspace package in Cargo.lock: ${name}`,
  );
  const versionMatch = /^version\s*=\s*"([^"]+)"\s*$/m.exec(block);
  assert.ok(versionMatch?.[1], `Missing version for ${name} in Cargo.lock`);
  assert.match(
    versionMatch[1],
    SEMVER_RE,
    `Malformed version for ${name} in Cargo.lock: ${versionMatch[1]}`,
  );
  ctx.matched.add(name);

  return block.replace(
    /^version\s*=\s*"[^"]+"\s*$/m,
    `version = "${ctx.nextVersion}"`,
  );
}

export function updateCargoLockWorkspaceVersions(
  lockText: string,
  memberNames: readonly string[],
  nextVersion: string,
): string {
  assert.match(nextVersion, SEMVER_RE, `Invalid semver: ${nextVersion}`);
  assert.ok(memberNames.length > 0, "Expected at least one workspace member");
  const memberSet = new Set(memberNames);
  assert.equal(
    memberSet.size,
    memberNames.length,
    "Duplicate workspace member package names",
  );
  const parts = lockText.split(/(?=^\[\[package\]\]\s*$)/m);
  const matched = new Set<string>();
  const ctx: LockUpdateContext = { memberSet, nextVersion, matched };
  const updated = parts.map((part) =>
    part.startsWith("[[package]]") ? updatePackageBlock(part, ctx) : part,
  );
  const missing = [...memberSet].filter((name) => !matched.has(name));
  assert.equal(
    missing.length,
    0,
    `Workspace members missing from Cargo.lock: ${missing.join(", ")}`,
  );

  return updated.join("");
}

export function syncCargoWorkspaceVersion(
  repoRoot: string,
  nextVersion: string,
): string[] {
  assert.match(nextVersion, SEMVER_RE, `Invalid semver: ${nextVersion}`);
  const tomlPath = join(repoRoot, "Cargo.toml");
  const lockPath = join(repoRoot, "Cargo.lock");
  assert.ok(existsSync(tomlPath), `Missing Cargo.toml at ${tomlPath}`);
  assert.ok(existsSync(lockPath), `Missing Cargo.lock at ${lockPath}`);
  const oldToml = readFileSync(tomlPath, "utf8");
  const newToml = updateCargoTomlVersion(oldToml, nextVersion);
  const memberNames = extractWorkspaceMembers(oldToml).map((member) => {
    const memberTomlPath = join(repoRoot, member, "Cargo.toml");
    assert.ok(
      existsSync(memberTomlPath),
      `Missing workspace member Cargo.toml: ${member}`,
    );

    return extractMemberPackageName(readFileSync(memberTomlPath, "utf8"));
  });
  const oldLock = readFileSync(lockPath, "utf8");
  const newLock = updateCargoLockWorkspaceVersions(
    oldLock,
    memberNames,
    nextVersion,
  );
  const changed: string[] = [];
  if (newToml !== oldToml) {
    writeFileSync(tomlPath, newToml);
    changed.push("Cargo.toml");
  }
  if (newLock !== oldLock) {
    writeFileSync(lockPath, newLock);
    changed.push("Cargo.lock");
  }

  return changed;
}
