import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export function exec(cwd: string, file: string, ...args: string[]): string {
  const result = spawnSync(file, args, { cwd, encoding: "utf8" });
  assert.equal(result.status, 0, `${file} ${args.join(" ")}: ${result.stderr}`);

  return result.stdout.trim();
}

export function signingKey(path: string): string {
  exec(".", "ssh-keygen", "-qt", "ed25519", "-N", "", "-C", "test", "-f", path);

  return readFileSync(`${path}.pub`, "utf8");
}

export interface Fixture {
  directory: string;
  source: string;
  origin: string;
  cleanup(): void;
  git(...args: string[]): string;
  change(path: string, text: string, message: string): string;
}

/** A pushed repository with one unreleased feature and SSH signing configured. */
export function fixture(): Fixture {
  const directory = mkdtempSync(join(tmpdir(), "foreman-release-test-"));
  const source = join(directory, "source");
  const origin = join(directory, "origin.git");
  mkdirSync(source);
  exec(directory, "git", "init", "--bare", origin);
  exec(source, "git", "init", "-b", "main");

  const git = (...args: string[]) => exec(source, "git", ...args);

  const key = join(directory, "signing-key");
  const signers = join(directory, "allowed-signers");
  writeFileSync(signers, `release@example.test ${signingKey(key)}`);
  git("remote", "add", "origin", origin);
  for (const [name, value] of [
    ["user.name", "Release Test"],
    ["user.email", "release@example.test"],
    ["commit.gpgsign", "false"],
    ["gpg.format", "ssh"],
    ["user.signingkey", key],
    ["gpg.ssh.allowedSignersFile", signers],
  ] as const)
    git("config", name, value);

  const change = (path: string, text: string, message: string) => {
    mkdirSync(join(source, path, ".."), { recursive: true });
    writeFileSync(join(source, path), text);
    git("add", "--", path);
    git("-c", "commit.gpgsign=false", "commit", "-m", message);

    return git("rev-parse", "HEAD");
  };

  writeInitialSource(source);
  git("add", ".");
  git("commit", "-m", "feat(package): initial package");
  git("push", "-u", "origin", "main");

  return {
    directory,
    source,
    origin,
    git,
    change,
    cleanup: () => rmSync(directory, { recursive: true, force: true }),
  };
}

function writeInitialSource(source: string): void {
  mkdirSync(join(source, "crates/foreman-cli/src"), { recursive: true });
  mkdirSync(join(source, "changes"));
  for (const [path, text] of [
    [
      "package.json",
      '{"name":"@vulcancodehq/foreman","version":"0.1.0","private":true,"scripts":{}}\n',
    ],
    ["crates/foreman-cli/src/main.rs", "first\n"],
    [".gitignore", "node_modules/\ntarget/\n"],
    [
      "changes/100-package.md",
      "# feat(package): package foreman\n\n## What changed\nA package.\n",
    ],
  ] as const)
    writeFileSync(join(source, path), text);
}
