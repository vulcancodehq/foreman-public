import { PublicFailure } from "./failure.ts";
import { run, sudo, type CommandResult } from "./process.ts";

/** Reads `id -u`, and refuses any answer that proves neither presence nor absence. */
export function accountPresence(
  user: string,
  { code, stderr }: CommandResult,
): boolean {
  if (code === 0) return true;
  if (code === 1 && stderr.trim() === `id: ${user}: no such user`) return false;
  throw new PublicFailure(`The lookup of ${user} was inconclusive`);
}

export const accountExists = async (user: string): Promise<boolean> =>
  accountPresence(
    user,
    await run("/usr/bin/id", ["-u", user], { allowFailure: true }),
  );

/** Reads `stat`, and refuses any error other than a missing file. */
export function pathPresence({ code, stderr }: CommandResult): boolean {
  if (code === 0) return true;
  if (code === 1 && /^stat: .*: No such file or directory$/.test(stderr.trim()))
    return false;
  throw new PublicFailure("A path lookup was inconclusive");
}

/** Reads `launchctl print`, which exits with 113 for a job that its domain does not have. */
export function jobPresence(
  label: string,
  { code, stderr }: CommandResult,
): boolean {
  if (code === 0) return true;
  if (code === 113 && stderr.includes(`Could not find service "${label}" in `))
    return false;
  throw new PublicFailure(`The launchd lookup of ${label} was inconclusive`);
}

/** Looks as root, because some parents are private. It does not follow a final link. */
export const pathExists = async (path: string): Promise<boolean> =>
  pathPresence(
    await sudo(["/usr/bin/stat", "-f", "%HT", path], { allowFailure: true }),
  );
