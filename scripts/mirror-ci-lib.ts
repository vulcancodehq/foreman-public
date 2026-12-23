import {
  spawnSync,
  type SpawnSyncOptionsWithStringEncoding,
} from "node:child_process";
import {
  closeSync,
  mkdtempSync,
  openSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { jsonRecord } from "./distribution/json.ts";

export const RELEASE_WORKFLOW = "build-binaries.yml";
export type MirrorEvent = "push" | "workflow_dispatch";

type Command = {
  file: "git" | "tar" | "gh";
  args: string[];
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  stdoutFile?: string;
  timeoutMs?: number | undefined;
};

type CommandResult = {
  status: number | null;
  stdout: string;
  stderr?: string | null;
};

export interface MirrorRuntime {
  run: (command: Command) => CommandResult;
  now: () => number;
  sleep: (ms: number) => Promise<void>;
  log: (line: string) => void;
  warn: (line: string) => void;
}

type Spawn = (
  file: string,
  args: string[],
  options: SpawnSyncOptionsWithStringEncoding,
) => CommandResult;

export const commandRunner =
  (spawn: Spawn): MirrorRuntime["run"] =>
  ({ file, args, cwd, env, stdoutFile, timeoutMs }) => {
    const output = stdoutFile ? openSync(stdoutFile, "wx", 0o600) : null;
    try {
      return spawn(file, args, {
        cwd,
        env,
        timeout: timeoutMs,
        encoding: "utf8",
        stdio: ["ignore", output ?? "pipe", "pipe"],
      });
    } finally {
      if (output !== null) closeSync(output);
    }
  };

export const systemRuntime: MirrorRuntime = {
  run: commandRunner(spawnSync),
  now: () => performance.now(),
  sleep,
  log: console.log,
  warn: console.error,
};

export interface Mirror {
  repo: string;
  token: string;
  secrets: string[];
  env: NodeJS.ProcessEnv;
  runtime: MirrorRuntime;
}

export function redact(mirror: Mirror, message: string): string {
  return mirror.secrets.reduce(
    (safe, secret) => safe.replaceAll(secret, "[REDACTED]"),
    message,
  );
}

function execute(
  mirror: Mirror,
  command: Command,
  allowed = [0],
): CommandResult {
  const result = mirror.runtime.run({
    ...command,
    env: { ...mirror.env, ...command.env },
  });
  if (result.status === null || !allowed.includes(result.status)) {
    const stderr = redact(mirror, result.stderr ?? "")
      .trim()
      .replace(/[\r\n]+/g, " ")
      .slice(0, 500);
    const invocation = redact(
      mirror,
      `${command.file} ${command.args.join(" ")}`,
    );
    throw new Error(
      `${invocation} failed (status ${result.status ?? "unavailable"})${stderr ? `: ${stderr}` : ""}`,
    );
  }

  return result;
}

export function git(mirror: Mirror, args: string[], cwd?: string): string {
  return execute(mirror, { file: "git", args, cwd }).stdout.trim();
}

const ghCommand = (mirror: Mirror, args: string[]) => ({
  file: "gh" as const,
  args,
  env: {
    GH_HOST: "github.com",
    GH_TOKEN: mirror.token,
    GH_PROMPT_DISABLED: "1",
  },
});

export function gh(mirror: Mirror, ...args: string[]): string {
  return execute(mirror, ghCommand(mirror, args)).stdout;
}

const askpassScript = `#!/bin/sh
case "$1" in
  Username*) printf '%s\\n' x-access-token ;;
  Password*) printf '%s\\n' "$MIRROR_PUSH_TOKEN" ;;
  *) exit 1 ;;
esac
`;

export interface MirrorCheckout {
  mirror: Mirror;
  temp: string;
  path: string;
  url: string;
  askpass: string;
}

export function withMirrorCheckout<T>(
  mirror: Mirror,
  work: (checkout: MirrorCheckout) => T,
): T {
  const temp = mkdtempSync(join(tmpdir(), "foreman-mirror-"));
  try {
    const askpass = join(temp, "askpass");
    writeFileSync(askpass, askpassScript, { mode: 0o700 });

    return work({
      mirror,
      temp,
      path: join(temp, "checkout"),
      url: `https://github.com/${mirror.repo}.git`,
      askpass,
    });
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

export function remoteGit(
  checkout: MirrorCheckout,
  args: string[],
  cwd = checkout.path,
): string {
  return execute(checkout.mirror, {
    file: "git",
    args: ["-c", "credential.helper=", ...args],
    cwd,
    env: {
      GIT_ASKPASS: checkout.askpass,
      GIT_TERMINAL_PROMPT: "0",
      LC_ALL: "C",
      MIRROR_PUSH_TOKEN: checkout.mirror.token,
    },
  }).stdout.trim();
}

export function cloneMain(checkout: MirrorCheckout): void {
  remoteGit(
    checkout,
    [
      "clone",
      "--depth=1",
      "--no-tags",
      "--branch",
      "main",
      checkout.url,
      checkout.path,
    ],
    checkout.temp,
  );
}

export function stageSnapshot(checkout: MirrorCheckout, source: string): void {
  for (const entry of readdirSync(checkout.path)) {
    if (entry !== ".git")
      rmSync(join(checkout.path, entry), { recursive: true, force: true });
  }
  const archive = join(checkout.temp, "source.tar");
  git(checkout.mirror, [
    "archive",
    "--format=tar",
    "--output",
    archive,
    source,
  ]);
  execute(checkout.mirror, {
    file: "tar",
    args: ["-xf", archive],
    cwd: checkout.path,
  });
  git(checkout.mirror, ["add", "-A", "--force"], checkout.path);
}

export function hasStagedChanges(checkout: MirrorCheckout): boolean {
  const result = execute(
    checkout.mirror,
    { file: "git", args: ["diff", "--cached", "--quiet"], cwd: checkout.path },
    [0, 1],
  );

  return result.status === 1;
}

const botName = "foreman-mirror[bot]";
const botEmail = "foreman-mirror@vulcancode.dev";
const mirrorSigning = ["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"];

export function commitSnapshot(
  checkout: MirrorCheckout,
  message: string,
  allowEmpty = false,
): void {
  execute(checkout.mirror, {
    file: "git",
    args: [
      ...mirrorSigning,
      "commit",
      ...(allowEmpty ? ["--allow-empty"] : []),
      "-m",
      message,
    ],
    cwd: checkout.path,
    env: {
      GIT_AUTHOR_NAME: botName,
      GIT_AUTHOR_EMAIL: botEmail,
      GIT_COMMITTER_NAME: botName,
      GIT_COMMITTER_EMAIL: botEmail,
    },
  });
}

export function pushTag(checkout: MirrorCheckout, tag: string): void {
  git(checkout.mirror, [...mirrorSigning, "tag", tag, "HEAD"], checkout.path);
  remoteGit(checkout, [
    "push",
    "--no-follow-tags",
    "origin",
    `refs/tags/${tag}:refs/tags/${tag}`,
  ]);
}

export function api(
  mirror: Mirror,
  path: string,
  timeoutMs?: number,
): Record<string, unknown> {
  const args = ["api", `repos/${mirror.repo}/${path}`];
  const command = { ...ghCommand(mirror, args), timeoutMs };

  return jsonRecord(JSON.parse(execute(mirror, command).stdout));
}

export function downloadApi(
  mirror: Mirror,
  path: string,
  stdoutFile: string,
): void {
  const args = ["api", `repos/${mirror.repo}/${path}`];
  execute(mirror, { ...ghCommand(mirror, args), stdoutFile });
}
