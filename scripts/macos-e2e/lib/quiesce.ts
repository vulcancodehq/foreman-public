import { positiveInteger, rows, text } from "../../packaging/json-fields.ts";
import { SIDECARS, USERS, uidOf, type Uids } from "./accounts.ts";
import { PublicFailure, publicMessage } from "./failure.ts";
import { foremanJson } from "./foreman.ts";
import {
  hasAbandonedCommands,
  run,
  sudo,
  until,
  type Clock,
  type Executor,
} from "./process.ts";
import { bootOut, isLoaded, type TeardownOptions } from "./services.ts";

const ENDED = ["exited", "merged", "retired"];

async function stopLanes(options: TeardownOptions): Promise<void> {
  if (!(await isLoaded("foremand", options))) return;
  const current = await foremanJson(["status"], options);
  for (const lane of rows(current, "lanes"))
    if (!ENDED.includes(text(lane, "state")))
      await foremanJson(
        ["stop", text(lane, "repo"), String(positiveInteger(lane, "issue"))],
        options,
      );
}

/** `pkill` exits with 1 and prints nothing when no process matches. `sudo` explains its errors. */
async function killProcesses(
  uid: number,
  options: TeardownOptions,
): Promise<void> {
  const args = ["/usr/bin/pkill", "-KILL", "-U", String(uid)];
  const { code, stderr } = await sudo(args, { ...options, allowFailure: true });
  if (code !== 0 && (code !== 1 || stderr.trim() !== ""))
    throw new PublicFailure("The lane processes could not be signalled");
}

/** Reads the PID and both UIDs. macOS prints the UID of `nobody` as -2. */
function processRow(line: string): number[] {
  const [, ...ids] = /^\s*(\d+)\s+(-?\d+)\s+(-?\d+)\s*$/.exec(line) ?? [];
  if (ids.length === 0)
    throw new PublicFailure("The process listing is malformed");

  return ids.map(Number);
}

/** Counts processes that run with, or were started by, `uid`. A listing without us is not one. */
async function countProcesses(
  uid: number,
  options: TeardownOptions,
): Promise<number> {
  const args = ["-axo", "pid=,uid=,ruid="];
  const { stdout } = await run("/bin/ps", args, options);
  const processes = stdout
    .split("\n")
    .filter((line) => line.trim() !== "")
    .map(processRow);
  if (!processes.some(([pid]) => pid === process.pid))
    throw new PublicFailure("The process listing is incomplete");

  return processes.filter(([, ...uids]) => uids.includes(uid)).length;
}

const endProcesses = (user: string, uid: number, options: TeardownOptions) =>
  until(
    `the last process of ${user} to end`,
    async () => {
      await killProcesses(uid, options);

      return (await countProcesses(uid, options)) === 0;
    },
    options,
  );

export interface QuiesceOptions {
  /** Skips the orderly lane stop and shortens each wait, because a cancelled runner has seconds. */
  urgent: boolean;
  execute?: Executor;
  clock?: Clock;
}

/** Stops every lane, foremand and sidecar, and proves that no lane process is left. */
export async function quiesceHost(
  uids: Uids,
  { urgent, execute, clock }: QuiesceOptions,
): Promise<void> {
  const options: TeardownOptions = {
    uninterruptible: true,
    timeoutMs: urgent ? 2_000 : 75_000,
    execute,
    clock,
  };
  const failures: unknown[] = [];

  const attempt = async (work: () => Promise<unknown>) => {
    try {
      await work();
    } catch (error) {
      failures.push(error);
    }
  };

  await attempt(() =>
    until(
      "abandoned commands to end",
      () => Promise.resolve(!hasAbandonedCommands()),
      options,
    ),
  );
  if (!urgent) await attempt(() => stopLanes(options));
  await attempt(() => bootOut("foremand", options));
  await Promise.all(
    SIDECARS.map(({ name }) => attempt(() => bootOut(name, options))),
  );
  for (const user of [USERS.primary, USERS.routed])
    await attempt(() => endProcesses(user, uidOf(uids, user), options));
  if (failures.length > 0)
    throw new PublicFailure(failures.map(publicMessage).join("; "));
}
