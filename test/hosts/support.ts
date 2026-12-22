import assert from "node:assert/strict";
import {
  accessSync,
  closeSync,
  constants,
  cpSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir, userInfo } from "node:os";
import { delimiter, dirname, isAbsolute, join, resolve } from "node:path";
import { run } from "../../scripts/distribution/generate.ts";
import { isolateDistributionGitDiscovery } from "../support/distribution-env.ts";

const gitCeiling = isolateDistributionGitDiscovery();

export const AGY_PAIR_SKILLS = [
  "config",
  "design",
  "implement",
  "land",
  "result",
  "review",
  "status",
  "status-qa",
] as const;

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function readJsonRecord(path: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(readFileSync(path, "utf8"));
  assert.ok(isRecord(parsed), `Expected JSON object in ${path}`);

  return parsed;
}

export function normalizePathEnv(pathEnv = process.env.PATH ?? ""): string {
  return pathEnv
    .split(delimiter)
    .filter((entry) => entry.length > 0)
    .map((entry) => (isAbsolute(entry) ? entry : resolve(entry)))
    .join(delimiter);
}

export function isExecutable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK);
    const stat = statSync(path);

    return stat.isFile() && (stat.mode & 0o111) !== 0;
  } catch {
    return false;
  }
}

export function hasExecutable(
  command: string,
  pathEnv = process.env.PATH ?? "",
): boolean {
  return normalizePathEnv(pathEnv)
    .split(delimiter)
    .some((dir) => dir.length > 0 && isExecutable(join(dir, command)));
}

export function lanePtyDenied(): boolean {
  if (
    process.platform !== "darwin" ||
    process.env.FOREMAN_LANE_CAP === undefined
  )
    return false;
  try {
    closeSync(openSync("/dev/ptmx", constants.O_RDWR | constants.O_NOCTTY));

    return false;
  } catch (error) {
    // The macOS Seatbelt write fence denies opening /dev/ptmx read/write.
    if (error instanceof Error && "code" in error && error.code === "EPERM")
      return true;
    throw error;
  }
}

export function fixtureToolEnv(
  temp: string,
  pathEnv = process.env.PATH ?? "",
): NodeJS.ProcessEnv {
  return {
    PATH: normalizePathEnv(pathEnv),
    TMPDIR: temp,
    GIT_CEILING_DIRECTORIES: gitCeiling,
  };
}

export function disposableHostEnv(
  home: string,
  pathEnv = process.env.PATH ?? "",
): NodeJS.ProcessEnv {
  const resolvedHome = realpathSync(home);
  assert.notEqual(resolvedHome, realpathSync(homedir()));
  assert.notEqual(resolvedHome, realpathSync(userInfo().homedir));

  return {
    ...fixtureToolEnv(dirname(resolvedHome), pathEnv),
    HOME: home,
    CODEX_HOME: join(home, ".codex"),
    CLAUDE_CONFIG_DIR: join(home, ".claude"),
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_CACHE_HOME: join(home, ".cache"),
    XDG_STATE_HOME: join(home, ".state"),
    DISABLE_AUTOUPDATER: "1",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    AGY_CLI_DISABLE_AUTO_UPDATE: "1",
    AGY_CLI_FORCE_FILE_TOKEN_STORAGE: "1",
  };
}

export function listRelativeRegularFiles(
  directory: string,
  prefix = "",
): string[] {
  const files: string[] = [];
  for (const entry of readdirSync(join(directory, prefix), {
    withFileTypes: true,
  })) {
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    assert.ok(!entry.isSymbolicLink(), `Unexpected symlink: ${rel}`);
    if (entry.isDirectory()) {
      files.push(...listRelativeRegularFiles(directory, rel));
    } else {
      assert.ok(entry.isFile(), `Unexpected non-regular file: ${rel}`);
      files.push(rel);
    }
  }

  return files.sort();
}

export function createRepoFixture(
  root: string,
  options: { prefix?: string } = {},
): { lab: string; source: string } {
  const { prefix = "foreman-hosts-" } = options;
  const lab = realpathSync(mkdtempSync(join(tmpdir(), prefix)));
  try {
    const source = join(lab, "source");
    mkdirSync(source);
    const deleted = new Set(
      run(root, "git", ["ls-files", "-d"]).split("\n").filter(Boolean),
    );
    for (const path of run(root, "git", [
      "ls-files",
      "-co",
      "--exclude-standard",
    ]).split("\n")) {
      if (
        !path ||
        deleted.has(path) ||
        path === "node_modules" ||
        path.startsWith("node_modules/")
      )
        continue;
      mkdirSync(dirname(join(source, path)), { recursive: true });
      cpSync(join(root, path), join(source, path));
    }
    run(source, "git", ["init", "-b", "main"]);
    run(source, "git", ["config", "user.name", "Host Test"]);
    run(source, "git", ["config", "user.email", "host@example.test"]);
    run(source, "git", ["config", "commit.gpgsign", "false"]);
    run(source, "git", ["add", "."]);
    run(source, "git", ["commit", "-m", "fixture"]);

    return { lab, source };
  } catch (error) {
    rmSync(lab, { recursive: true, force: true });
    throw error;
  }
}

export function commitSecondHostMarker(source: string): void {
  for (const path of [
    "claude/commands/status.md",
    "codex/skills/status/SKILL.md",
    "agy/skills/status/SKILL.md",
  ]) {
    const target = join(source, "packages/pair/hosts", path);
    writeFileSync(
      target,
      `${readFileSync(target, "utf8")}\nDisposable second release marker.\n`,
    );
  }
  run(source, "git", ["add", "."]);
  run(source, "git", ["commit", "-m", "second fixture"]);
}
