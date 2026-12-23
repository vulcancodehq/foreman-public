import { cpSync, constants, mkdirSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import { USERS, reserveUids, uidOf, type Uids } from "./accounts.ts";
import type { Mode } from "./configure.ts";
import { PublicFailure } from "./failure.ts";
import { GH_FIXTURE_ENV } from "./fake-gh.ts";
import { DRIVERS, NODE } from "./layout.ts";
import {
  OfflineFence,
  verifyFounderFence,
  type RootCommand,
} from "./offline-fence.ts";
import type { Artifacts } from "./prepared.ts";
import { asUser, run, runJson, sudo } from "./process.ts";
import { FOUNDER_NETWORK_FENCE } from "./seatbelt.ts";

/** The disposable host as the scenarios see it. Scenarios share it, so provisioning runs once. */
export interface Host {
  repoRoot: string;
  founder: string;
  group: string;
  uids: Uids;
  artifacts: Artifacts;
  /** Writable copy of the release fixture that the fake `gh` serves. */
  gh: string;
  fence: OfflineFence;
  mode?: Mode;
  /** Ends the fake GitHub, which would otherwise keep this process alive. */
  closeLoopback?: () => Promise<void>;
  repositoryRegistered: boolean;
}

const runAsRoot: RootCommand = async (program, args, input) => {
  const lookup = args.includes("get");
  const { stdout, stderr } = await sudo([program, ...args], {
    input,
    allowFailure: lookup,
    uninterruptible: true,
  });

  return `${stdout}\n${stderr}`;
};

export async function openHost(
  repoRoot: string,
  artifacts: Artifacts,
): Promise<Host> {
  const identity = async (flag: string) =>
    (await run("/usr/bin/id", [flag])).stdout.trim();

  const founder = await identity("-un");
  const group = await identity("-gn");
  if (!/^[a-z_][a-z0-9_-]*$/i.test(founder))
    throw new PublicFailure("The founder account has an unsupported name");
  const probe = join(repoRoot, "scripts/macos-e2e/drivers/egress-probe.ts");
  await verifyFounderFence((name) =>
    runJson("/usr/bin/sandbox-exec", [
      "-p",
      FOUNDER_NETWORK_FENCE,
      process.execPath,
      probe,
      name,
    ]),
  );
  const gh = join(homedir(), "gh-fixture");
  mkdirSync(homedir(), { recursive: true, mode: 0o700 });
  cpSync(artifacts.gh, gh, {
    recursive: true,
    mode: constants.COPYFILE_FICLONE,
  });
  const uids = await reserveUids();
  const lanes: string[] = [USERS.primary, USERS.routed];
  const services = Object.values(USERS).filter((user) => !lanes.includes(user));
  const fence = await OfflineFence.raise(runAsRoot, {
    lanes: lanes.map((user) => uidOf(uids, user)),
    services: services.map((user) => uidOf(uids, user)),
  });

  return {
    repoRoot,
    founder,
    group,
    uids,
    artifacts,
    gh,
    fence,
    repositoryRegistered: false,
  };
}

/** Proves the PF fence for one account. Call it before that account runs any service. */
export async function verifyEgressBlocked(
  host: Host,
  user: string,
): Promise<void> {
  const uid = uidOf(host.uids, user);
  await host.fence.verifyAccount({ user, uid }, (name) => probeAs(user, name));
}

async function probeAs(user: string, ...args: string[]): Promise<Fields> {
  const probe = [NODE, `${DRIVERS}/egress-probe.ts`, ...args];

  return jsonRecord(JSON.parse((await asUser(user, probe)).stdout));
}

/**
 * Proves that the founder and every service reach a loopback port, and that PF keeps both lanes
 * from it.
 */
export async function verifyLowPort(host: Host, port: number): Promise<void> {
  const lanes: string[] = [USERS.primary, USERS.routed];
  const services = Object.values(USERS).filter((user) => !lanes.includes(user));
  const probe = ["loopback-tcp", String(port)];
  const reached = [
    await runJson(NODE, [`${DRIVERS}/egress-probe.ts`, ...probe]),
  ];
  for (const user of services) reached.push(await probeAs(user, ...probe));
  if (reached.some(({ status }) => status !== "connected"))
    throw new PublicFailure("A service cannot reach a port of the suite");
  for (const user of lanes)
    await host.fence.verifyLowPort(
      { user, uid: uidOf(host.uids, user) },
      port,
      () => probeAs(user, ...probe),
    );
}

export const upgradeEnvironment = (host: Host): NodeJS.ProcessEnv => ({
  ...process.env,
  PATH: `${DRIVERS}:${process.env.PATH ?? ""}`,
  [GH_FIXTURE_ENV]: host.gh,
});
