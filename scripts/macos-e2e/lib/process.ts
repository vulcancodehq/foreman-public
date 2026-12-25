import {
  execFile,
  type ChildProcess,
  type ExecFileException,
} from "node:child_process";
import { basename } from "node:path";
import { performance } from "node:perf_hooks";
import { setTimeout as delay } from "node:timers/promises";
import { jsonRecord } from "../../distribution/json.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import {
  CommandFailure,
  PublicFailure,
  recordDiagnostic,
  type ExitStatus,
  type PublicCode,
} from "./failure.ts";

export interface CommandOptions {
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  input?: string;
  timeoutMs?: number;
  /** Returns a non-zero exit code. A command without an exit code still throws. */
  allowFailure?: boolean;
  /** Also runs after `interruptCommands`, which teardown needs. */
  uninterruptible?: boolean;
  /** Finds the public reason of a failure in the command's output. */
  codeOf?: (stdout: string) => PublicCode | undefined;
  /** Replaces the child process in tests. */
  execute?: Executor;
}

export type Executor = (
  program: string,
  args: readonly string[],
  options: CommandOptions,
) => Promise<Execution>;

export interface CommandResult {
  code: number;
  stdout: string;
  stderr: string;
}

export interface Execution {
  status: ExitStatus;
  stdout: string;
  stderr: string;
  /** Settles when a command that `run` no longer waits for has really ended. */
  ended?: Promise<unknown>;
}

const MAX_OUTPUT_BYTES = 16 * 1024 * 1024;
const interruption = new AbortController();
const abandoned = new Set<Promise<unknown>>();

/** Whether a command that this process stopped waiting for could still change the host. */
export const hasAbandonedCommands = () => abandoned.size > 0;

/** Ends every running command and refuses later ones, except those that teardown runs. */
export function interruptCommands(): void {
  interruption.abort();
}

/** Settles with `work`, or rejects as soon as commands are interrupted. */
export async function orInterrupted<T>(work: Promise<T>): Promise<T> {
  const { signal } = interruption;
  const { promise, reject } = Promise.withResolvers<never>();

  const interrupt = () => {
    reject(new PublicFailure("A request was interrupted"));
  };

  if (signal.aborted) interrupt();
  else signal.addEventListener("abort", interrupt);
  try {
    return await Promise.race([work, promise]);
  } finally {
    signal.removeEventListener("abort", interrupt);
  }
}

/** Starts `work` unless commands are already interrupted, and aborts its signal once they are. */
export async function abortable<T>(
  work: (interrupted: AbortSignal) => Promise<T>,
): Promise<T> {
  const { signal } = interruption;
  if (signal.aborted) throw new PublicFailure("A request was interrupted");

  return orInterrupted(work(signal));
}

function exitStatus(error: ExecFileException | null): ExitStatus {
  if (!error) return 0;
  if (typeof error.code === "number") return error.code;

  return error.signal ? "signal" : "error";
}

const pendingExit = (child: ChildProcess) =>
  child.pid !== undefined &&
  child.exitCode === null &&
  child.signalCode === null
    ? new Promise((exited) => child.once("exit", exited))
    : undefined;

const executeChild: Executor = (program, args, options) => {
  const { cwd, env, input = "", timeoutMs = 30_000 } = options;
  const { signal } = interruption;
  const interruptible = options.uninterruptible !== true;
  if (interruptible && signal.aborted)
    return Promise.resolve({ status: "interrupted", stdout: "", stderr: "" });

  return new Promise((resolve) => {
    const settle = (status: ExitStatus, stdout = "", stderr = "") => {
      clearTimeout(timer);
      signal.removeEventListener("abort", interrupt);
      resolve({ status, stdout, stderr, ended: pendingExit(child) });
    };

    const child = execFile(
      program,
      args,
      { cwd, env, maxBuffer: MAX_OUTPUT_BYTES },
      (error, stdout, stderr) => {
        settle(exitStatus(error), stdout, stderr);
      },
    );

    // The founder cannot signal a root-owned `sudo`, so this does not wait for the exit.
    // A denied `kill` runs the callback above before it returns, so this settles first.
    const abandon = (status: ExitStatus) => {
      settle(status);
      child.kill("SIGKILL");
      child.stdout?.destroy();
      child.stderr?.destroy();
      child.unref();
    };

    const interrupt = () => {
      abandon("interrupted");
    };

    const timer = setTimeout(() => {
      abandon("timeout");
    }, timeoutMs);
    if (interruptible) signal.addEventListener("abort", interrupt);
    child.stdin?.on("error", () => {
      child.stdin?.destroy();
    });
    child.stdin?.end(input);
  });
};

const SANDBOX_FLAGS = ["-D", "-f", "-n", "-p"];
const SANDBOXED = ["foreman", "node", "pair"];

/** The program that a wrapper runs, or the program itself. An unknown sandboxed one has no name. */
function subjectOf(program: string, args: readonly string[]): string {
  if (program === "/usr/bin/sudo")
    return args.find((arg) => arg.startsWith("/")) ?? program;
  if (program !== "/usr/bin/sandbox-exec") return program;
  let index = 0;
  while (SANDBOX_FLAGS.includes(args[index] ?? "")) index += 2;
  if (args[index] === "--") index += 1;
  const name = basename(args[index] ?? "");

  return SANDBOXED.includes(name) ? name : "";
}

/** Runs a program without a shell. Its raw output reaches only the private diagnostics. */
export async function run(
  program: string,
  args: readonly string[],
  options: CommandOptions = {},
): Promise<CommandResult> {
  const execute = options.execute ?? executeChild;
  const { status, stdout, stderr, ended } = await execute(
    program,
    args,
    options,
  );
  if (ended) {
    abandoned.add(ended);
    void ended.finally(() => abandoned.delete(ended));
  }
  if (
    typeof status !== "number" ||
    (status !== 0 && options.allowFailure !== true)
  ) {
    recordDiagnostic("command", { program, args, status, stderr, stdout });
    throw new CommandFailure(
      subjectOf(program, args),
      status,
      options.codeOf?.(stdout),
    );
  }

  return { code: status, stdout, stderr };
}

export async function runJson(
  program: string,
  args: readonly string[],
  options?: CommandOptions,
): Promise<Fields> {
  const { stdout } = await run(program, args, options);

  return jsonRecord(JSON.parse(stdout));
}

export interface Clock {
  now: () => number;
  pause: (milliseconds: number) => Promise<unknown>;
}

const systemClock: Clock = {
  now: () => performance.now(),
  pause: (milliseconds) => delay(milliseconds),
};

interface WaitOptions {
  timeoutMs?: number;
  intervalMs?: number;
  uninterruptible?: boolean;
  clock?: Clock;
}

function refuseInterrupted(description: string): void {
  if (interruption.signal.aborted)
    throw new PublicFailure(`Interrupted while waiting for ${description}`);
}

const POLL_INTERVAL_MS = 250;
const MAX_ATTEMPT_MS = 15_000;

/**
 * Polls a live service until `probe` returns something other than false or undefined. A probe starts
 * only while time is left. It must give `attemptMs` to a command whose failure it hides, so that a
 * hung command leaves time for another attempt.
 */
export async function until<T>(
  description: string,
  probe: (attemptMs: number) => Promise<T | false | undefined>,
  options: WaitOptions = {},
): Promise<T> {
  const {
    timeoutMs = 45_000,
    intervalMs = POLL_INTERVAL_MS,
    uninterruptible,
    clock = systemClock,
  } = options;
  const deadline = clock.now() + timeoutMs;
  let remainingMs = timeoutMs;
  while (remainingMs > 0) {
    if (uninterruptible !== true) refuseInterrupted(description);
    const result = await probe(Math.min(MAX_ATTEMPT_MS, remainingMs));
    if (result !== undefined && result !== false) return result;
    remainingMs = deadline - clock.now();
    if (remainingMs <= 0) break;
    await clock.pause(Math.min(intervalMs, remainingMs));
    remainingMs = deadline - clock.now();
  }
  throw new PublicFailure(`Timed out waiting for ${description}`);
}

export function sudo(
  args: readonly string[],
  options?: CommandOptions,
): Promise<CommandResult> {
  return run("/usr/bin/sudo", ["-n", ...args], options);
}

/** Runs a program as another account from `/`, which every account can enter. */
export function asUser(
  user: string,
  args: readonly string[],
  options?: CommandOptions,
): Promise<CommandResult> {
  return sudo(["-H", "-u", user, "--", "/usr/bin/env", ...args], {
    cwd: "/",
    ...options,
  });
}

export async function processGroup(pid: number): Promise<number> {
  const args = ["-o", "pgid=", "-p", String(pid)];
  const group = Number((await run("/bin/ps", args)).stdout.trim());
  if (!Number.isSafeInteger(group) || group < 2)
    throw new PublicFailure("A scripted process has no process group");

  return group;
}

/** Whether signal 0 gives ESRCH for a process, or for a group when `id` is negative. */
export function isGone(id: number): boolean {
  try {
    process.kill(id, 0);
  } catch (error) {
    if (!(error instanceof Error && "code" in error)) throw error;
    if (error.code === "ESRCH") return true;
    if (error.code !== "EPERM") throw error;
  }

  return false;
}
