import { run, type CommandOptions, type CommandResult } from "./process.ts";

/** Refuses every IP destination except loopback. Unix sockets stay reachable. */
export const FOUNDER_NETWORK_FENCE =
  '(version 1) (allow default) (deny network-outbound (remote ip)) (allow network-outbound (remote ip "localhost:*"))';

/**
 * Runs a founder-side program inside the network fence. Seatbelt refuses setuid programs, so
 * commands that call `sudo` cannot run here.
 */
export function fenced(
  args: readonly string[],
  options?: CommandOptions,
): Promise<CommandResult> {
  return run(
    "/usr/bin/sandbox-exec",
    ["-p", FOUNDER_NETWORK_FENCE, ...args],
    options,
  );
}
