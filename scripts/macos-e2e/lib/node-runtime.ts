import { realpathSync, statSync } from "node:fs";
import { dirname } from "node:path";
import { PublicFailure } from "./failure.ts";
import { ROOT_PROGRAM, installFile } from "./install.ts";
import { NODE } from "./layout.ts";
import { asUser, run, sudo } from "./process.ts";

/**
 * Whether `otool -L` lists a library that dyld finds relative to the executable. dyld follows a
 * link to the executable, but a copy in another directory loses such a library.
 */
export const linksRelativeLibraries = (libraries: string) =>
  /^\s+@(?:rpath|loader_path|executable_path)\//m.test(libraries);

function assertTraversable(path: string): void {
  for (let parent = dirname(path); ; parent = dirname(parent)) {
    if ((statSync(parent).mode & 0o001) === 0)
      throw new PublicFailure("Other accounts cannot reach this Node runtime");
    if (parent === dirname(parent)) return;
  }
}

export async function installNode(): Promise<void> {
  const node = realpathSync(process.execPath);
  if (node !== NODE) {
    const { stdout } = await run("/usr/bin/otool", ["-L", node]);
    if (linksRelativeLibraries(stdout)) {
      assertTraversable(node);
      await sudo(["/bin/ln", "-sfn", "--", node, NODE]);
    } else {
      await sudo(["/bin/rm", "-f", "--", NODE]);
      await installFile(node, NODE, ROOT_PROGRAM);
    }
  }
  const { stdout } = await asUser("nobody", [NODE, "--version"]);
  if (stdout.trim() !== process.version)
    throw new PublicFailure("The installed Node runtime has another version");
}
