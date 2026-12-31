import { spawn } from "node:child_process";
import { once } from "node:events";
import { lstat } from "node:fs/promises";
import { join } from "node:path";
import { isRecord } from "../../distribution/json.ts";
import { jobPresence } from "./absence.ts";
import { SIDECARS, type Sidecar } from "./accounts.ts";
import { RESTORING } from "./configure.ts";
import { PublicFailure, recordDiagnostic } from "./failure.ts";
import { founderRpc } from "./foreman.ts";
import { ROOT_FILE, installFile } from "./install.ts";
import {
  LANE_SOCKET,
  RUN_DIR,
  SHARE,
  daemonPlist,
  founderPaths,
  labelOf,
} from "./layout.ts";
import {
  run,
  sudo,
  until,
  type Clock,
  type CommandOptions,
} from "./process.ts";
import { FOUNDER_NETWORK_FENCE } from "./seatbelt.ts";

interface CompanionOptions {
  env?: Readonly<Record<string, string>>;
  stopTimeoutMs?: number;
}

export interface Companion {
  stdout: () => string;
  isRunning: () => boolean;
  stop: () => Promise<number | null>;
}

export async function withCompanion<T>(
  [program = "", ...args]: readonly string[],
  { env = {}, stopTimeoutMs = RESTORING.timeoutMs }: CompanionOptions,
  work: (companion: Companion) => Promise<T>,
): Promise<T> {
  const child = spawn(program, args, {
    env: { ...process.env, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const output = { stdout: "", stderr: "" };
  for (const name of ["stdout", "stderr"] as const)
    child[name].setEncoding("utf8").on("data", (chunk: string) => {
      output[name] += chunk;
    });

  const isRunning = () => child.exitCode === null && child.signalCode === null;

  const hasEnded = () => Promise.resolve(!isRunning());

  const end = async (signal: NodeJS.Signals, timeoutMs: number) => {
    child.kill(signal);
    const limits = { ...RESTORING, timeoutMs, intervalMs: 20 };
    await until(`a companion program to end on ${signal}`, hasEnded, limits);

    return child.exitCode;
  };

  const stop = () => end("SIGTERM", stopTimeoutMs);

  try {
    await once(child, "spawn");

    return await work({ stdout: () => output.stdout, isRunning, stop });
  } catch (error) {
    recordDiagnostic("companion program", { program, args, ...output });
    throw error;
  } finally {
    if (isRunning() && child.pid !== undefined)
      await stop().catch(() => end("SIGKILL", RESTORING.timeoutMs));
  }
}

const FENCE = ["/usr/bin/sandbox-exec", "-p", FOUNDER_NETWORK_FENCE];

export const withFencedCompanion: typeof withCompanion = (command, ...rest) =>
  withCompanion([...FENCE, ...command], ...rest);

/** Never a fixed UID: hosted runners do not log in as the first macOS user. */
export const guiDomain = () => `gui/${String(process.getuid?.())}`;

const isFounderService = (service: string) => service === "foremand";

function launchctl(
  service: string,
  args: readonly string[],
  options?: CommandOptions,
) {
  return isFounderService(service)
    ? run("/bin/launchctl", args, options)
    : sudo(["/bin/launchctl", ...args], options);
}

const jobOf = (service: string) =>
  `${isFounderService(service) ? guiDomain() : "system"}/${labelOf(service)}`;

/** The output of `launchctl print`, or undefined when launchd has no such job. */
export async function launchdState(
  service: string,
  options?: CommandOptions,
): Promise<string | undefined> {
  const result = await launchctl(service, ["print", jobOf(service)], {
    ...options,
    allowFailure: true,
  });

  return jobPresence(labelOf(service), result) ? result.stdout : undefined;
}

export const isLoaded = async (service: string, options?: CommandOptions) =>
  (await launchdState(service, options)) !== undefined;

export interface TeardownOptions extends CommandOptions {
  uninterruptible: true;
  timeoutMs: number;
  clock?: Clock;
}

async function pidOf(service: string): Promise<number | undefined> {
  const state = (await launchdState(service)) ?? "";
  const pid = /^\s*pid = (\d+)$/m.exec(state)?.[1];

  return pid === undefined ? undefined : Number(pid);
}

export const runningPid = (service: string) =>
  until(`${service} to run under launchd`, () => pidOf(service));

export async function sidecarPids(): Promise<Map<string, number>> {
  const pids = new Map<string, number>();
  for (const { name } of SIDECARS) pids.set(name, await runningPid(name));

  return pids;
}

export async function processOwner(pid: number): Promise<number> {
  const args = ["-o", "uid=", "-p", String(pid)];

  return Number((await run("/bin/ps", args)).stdout.trim());
}

export async function waitForSidecar(
  { name, runDir, sockets, ping }: Sidecar,
  controlPlane: boolean,
): Promise<void> {
  const socket = join(RUN_DIR, runDir, sockets.at(-1) ?? "");
  await until(`${name} to answer its ping`, async () => {
    const pid = await pidOf(name);
    const { ok, result } = await founderRpc(socket, ping, {});

    return (
      ok &&
      isRecord(result) &&
      result.pid === pid &&
      (name !== "brokerd" ||
        result.control_plane_app_configured === controlPlane)
    );
  });
}

/** The broker must be ready first, because foremand asks it only once for its App. */
export async function startSidecars(controlPlane: boolean): Promise<void> {
  for (const sidecar of SIDECARS) {
    const plist = daemonPlist(sidecar.name);
    const template = join(SHARE, "launchd", `${labelOf(sidecar.name)}.plist`);
    await installFile(template, plist, ROOT_FILE);
    await sudo(["/bin/launchctl", "bootstrap", "system", plist]);
    await waitForSidecar(sidecar, controlPlane);
  }
}

async function restart(service: string): Promise<void> {
  const before = await runningPid(service);
  await launchctl(service, ["kickstart", "-k", jobOf(service)]);
  await until(`${service} to restart`, async () => {
    const pid = await pidOf(service);

    return pid !== before && pid;
  });
}

export async function restartSidecars(
  names: readonly Sidecar["name"][],
  controlPlane: boolean,
): Promise<void> {
  for (const sidecar of SIDECARS.filter(({ name }) => names.includes(name))) {
    await restart(sidecar.name);
    await waitForSidecar(sidecar, controlPlane);
  }
}

const SESSION_VARIABLES = [
  "FOREMAN_GITHUB_TOKEN",
  "GH_TOKEN",
  "GITHUB_TOKEN",
  "MIRROR_PUSH_TOKEN",
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "ALL_PROXY",
  "NO_PROXY",
  "http_proxy",
  "https_proxy",
  "all_proxy",
  "no_proxy",
  "GIT_ASKPASS",
];

async function cleanLoginSession(): Promise<void> {
  for (const name of [...SESSION_VARIABLES, "SSH_AUTH_SOCK"])
    await run("/bin/launchctl", ["unsetenv", name]);
}

/**
 * Finds session variables in `ps -E` output, which appends the environment to the command. launchd
 * always sets XPC_SERVICE_NAME, so output without it shows no environment and proves nothing.
 */
export function inheritedVariables(command: string): string[] {
  const has = (name: string) => new RegExp(`\\s${name}=`).test(command);

  if (!has("XPC_SERVICE_NAME"))
    throw new PublicFailure("ps did not show the environment of foremand");

  return SESSION_VARIABLES.filter(has);
}

/** launchd gives every GUI job its own SSH_AUTH_SOCK, so that name proves nothing here. */
export async function foremandLeaks(): Promise<string[]> {
  const pid = String(await runningPid("foremand"));
  const args = ["-E", "-ww", "-o", "command=", "-p", pid];

  return inheritedVariables((await run("/bin/ps", args)).stdout);
}

async function waitForLaneSocket(): Promise<void> {
  await until("foremand to bind its lane socket", async () => {
    const entry = await lstat(LANE_SOCKET).catch(() => null);

    return entry?.isSocket();
  });
  if ((await foremandLeaks()).length > 0)
    throw new PublicFailure("foremand inherited a listed credential or proxy");
}

/** Ends foremand with SIGKILL and returns once launchd runs its successor. */
export async function crashForemand(): Promise<{
  before: number;
  after: number;
}> {
  const before = await runningPid("foremand");
  process.kill(before, "SIGKILL");
  const after = await until("launchd to restart foremand", async () => {
    const pid = await runningPid("foremand");

    return pid !== before && pid;
  });

  return { before, after };
}

export async function startForemand(): Promise<void> {
  await cleanLoginSession();
  const { agent } = founderPaths();
  await run("/bin/launchctl", ["bootstrap", guiDomain(), agent]);
  await waitForLaneSocket();
}

export async function restartForemand(): Promise<void> {
  await cleanLoginSession();
  await restart("foremand");
  await waitForLaneSocket();
}

export async function bootOut(
  service: string,
  options: TeardownOptions,
): Promise<void> {
  if (!(await isLoaded(service, options))) return;
  await launchctl(service, ["bootout", jobOf(service)], {
    ...options,
    allowFailure: true,
  });
  await until(
    `${service} to leave launchd`,
    async () => !(await isLoaded(service, options)),
    options,
  );
}
