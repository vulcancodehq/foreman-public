import type { Fields } from "../../packaging/json-fields.ts";
import { jsonRecord } from "../../distribution/json.ts";
import { unixRpc } from "../drivers/unix-rpc.ts";
import { FOREMAN } from "./layout.ts";
import {
  orInterrupted,
  run,
  until,
  type Clock,
  type CommandOptions,
  type Executor,
} from "./process.ts";
import { fenced } from "./seatbelt.ts";

export const founderRpc = (path: string, op: string, params: unknown) =>
  orInterrupted(unixRpc(path, op, params));

/** Calls the installed CLI inside the founder's network fence and parses its JSON output. */
export async function foremanJson(
  args: readonly string[],
  options?: CommandOptions,
): Promise<Fields> {
  const { stdout } = await fenced([FOREMAN, ...args, "--json"], {
    timeoutMs: 75_000,
    ...options,
  });

  return jsonRecord(JSON.parse(stdout));
}

/** Runs a CLI command that needs `sudo`, which Seatbelt would refuse. */
export async function privilegedForeman(
  args: readonly string[],
  options?: CommandOptions,
): Promise<{ code: number; output: Fields }> {
  const result = await run(FOREMAN, [...args, "--json"], {
    cwd: "/",
    timeoutMs: 300_000,
    allowFailure: true,
    ...options,
  });

  return { code: result.code, output: jsonRecord(JSON.parse(result.stdout)) };
}

export const status = (options?: CommandOptions) =>
  foremanJson(["status"], options);

export function waitForForemand(
  syncConfigured: boolean,
  { execute, clock }: { execute?: Executor; clock?: Clock } = {},
): Promise<Fields> {
  return until(
    "foremand to serve its control socket",
    async (timeoutMs) => {
      const current = await status({ execute, timeoutMs }).catch(() => null);

      return current?.github_sync_configured === syncConfigured && current;
    },
    { clock },
  );
}
