import { PublicFailure } from "./failure.ts";
import { LAST_LOGIN_UID } from "./packet-filter.ts";
import { run, sudo } from "./process.ts";

export interface Sidecar {
  name: "brokerd" | "relayd" | "reviewerd" | "qad" | "diagd";
  user: string;
  /** Child of the Foreman runtime directory that holds its sockets. */
  runDir: string;
  sockets: readonly string[];
  /** Operation that the last socket answers for the founder. */
  ping: string;
}

export const USERS = {
  primary: "foreman-lane",
  routed: "foreman-routed",
  broker: "foreman-broker",
  relay: "foreman-relay",
  reviewer: "foreman-reviewer",
  qa: "vulcan-qa",
  diag: "foreman-diagnostic",
} as const;

export const SIDECARS: readonly Sidecar[] = [
  {
    name: "brokerd",
    user: USERS.broker,
    runDir: "broker",
    sockets: ["broker.sock"],
    ping: "broker.ping",
  },
  {
    name: "relayd",
    user: USERS.relay,
    runDir: "relay",
    sockets: ["relay.sock"],
    ping: "relay.ping",
  },
  {
    name: "reviewerd",
    user: USERS.reviewer,
    runDir: "reviewer",
    sockets: ["reviewer.sock"],
    ping: "reviewer.ping",
  },
  {
    name: "qad",
    user: USERS.qa,
    runDir: "qa",
    sockets: ["qa-lane.sock", "qa-founder.sock"],
    ping: "qa.ping",
  },
  {
    name: "diagd",
    user: USERS.diag,
    runDir: "diag",
    sockets: ["diag.sock"],
    ping: "diag.ping",
  },
];

export type LaneAccount = "primary" | "routed";
export type Uids = ReadonlyMap<string, number>;

/** Picks a free UID for every account up front, so one PF ruleset covers accounts created later. */
export async function reserveUids(): Promise<Uids> {
  const { stdout } = await run("/usr/bin/dscl", [
    ".",
    "-list",
    "/Users",
    "UniqueID",
  ]);
  const taken = stdout
    .split("\n")
    .map((line) => Number(line.trim().split(/\s+/).at(-1)))
    .filter((uid) => Number.isSafeInteger(uid));
  const first = Math.max(LAST_LOGIN_UID, ...taken) + 1;

  return new Map(
    Object.values(USERS).map((user, index) => [user, first + index]),
  );
}

export function uidOf(uids: Uids, user: string): number {
  const uid = uids.get(user);
  if (uid === undefined)
    throw new PublicFailure(`No UID is reserved for ${user}`);

  return uid;
}

export const homeOf = (user: string) => `/Users/${user}`;

export async function createAccount(user: string, uid: number): Promise<void> {
  const record = homeOf(user);
  const attributes = {
    UserShell: "/bin/zsh",
    RealName: user,
    PrimaryGroupID: "20",
    NFSHomeDirectory: record,
    UniqueID: String(uid),
  };
  for (const [key, value] of Object.entries(attributes))
    await sudo(["/usr/bin/dscl", ".", "-create", record, key, value]);
  await sudo([
    "/usr/bin/install",
    "-d",
    "-o",
    user,
    "-g",
    "staff",
    "-m",
    "0700",
    "--",
    record,
  ]);
  await verifyAccountRecord(user, uid);
}

async function verifyAccountRecord(user: string, uid: number): Promise<void> {
  const home = homeOf(user);
  const names = ["NFSHomeDirectory", "UniqueID"];
  const record = await run("/usr/bin/dscl", [".", "-read", home, ...names]);
  const resolved = await run("/usr/bin/id", ["-u", user]);
  const mode = await sudo(["/usr/bin/stat", "-f", "%u:%Sg %Lp", home]);
  if (
    record.stdout.trim() !==
      `NFSHomeDirectory: ${home}\nUniqueID: ${String(uid)}` ||
    resolved.stdout.trim() !== String(uid) ||
    mode.stdout.trim() !== `${String(uid)}:staff 700`
  )
    throw new PublicFailure(`macOS did not create ${user} as requested`);
}
