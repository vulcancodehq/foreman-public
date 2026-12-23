import { readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { accountExists, pathExists } from "./absence.ts";
import { USERS } from "./accounts.ts";
import { PublicFailure } from "./failure.ts";
import {
  FOREMAN,
  FOREMAND,
  LIBEXEC,
  RUN_DIR,
  SHARE,
  SHARED,
  labelOf,
} from "./layout.ts";
import { isLoaded } from "./services.ts";

export async function assertPristineHost(): Promise<void> {
  const agent = `${labelOf("foremand")}.plist`;
  const paths = [
    FOREMAN,
    FOREMAND,
    LIBEXEC,
    SHARE,
    SHARED,
    RUN_DIR,
    join(homedir(), "Library/LaunchAgents", agent),
  ];
  for (const user of Object.values(USERS))
    if (await accountExists(user))
      throw new PublicFailure(`Refusing a host with the account ${user}`);
  for (const path of paths)
    if (await pathExists(path))
      throw new PublicFailure("Refusing a host with an existing installation");
  if (
    (await isLoaded("foremand")) ||
    readdirSync("/Library/LaunchDaemons").some((name) =>
      name.startsWith(labelOf("")),
    )
  )
    throw new PublicFailure("Refusing a host that runs Foreman services");
}
