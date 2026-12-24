import { mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { accountExists } from "./absence.ts";
import { SIDECARS, USERS, createAccount, uidOf } from "./accounts.ts";
import {
  configureBroker,
  configureBrokerSecrets,
  configureDiagnostics,
  configureForemand,
  configureLane,
  configureRelay,
  configureReviewerAndQa,
  configureSharedRoots,
  configureSudoers,
  installDrivers,
  type Mode,
} from "./configure.ts";
import { PublicFailure } from "./failure.ts";
import { waitForForemand } from "./foreman.ts";
import { verifyEgressBlocked, type Host } from "./host.ts";
import {
  ROOT_PROGRAM,
  installDirectory,
  installFile,
  installText,
  writePrivateFile,
} from "./install.ts";
import {
  DRIVERS,
  FOREMAND,
  HELPERS,
  LIBEXEC,
  NODE,
  PREFIX,
  SHARE,
  founderPaths,
} from "./layout.ts";
import { releaseAssets } from "./prepared.ts";
import { run, sudo } from "./process.ts";
import {
  restartForemand,
  restartSidecars,
  startForemand,
  startSidecars,
} from "./services.ts";

async function installRelease(host: Host, version: string): Promise<void> {
  const directory = join(host.gh, "releases", `v${version}`);
  const { native, distribution } = releaseAssets(version);
  await sudo(
    [
      "/usr/bin/tar",
      "-xpzf",
      join(directory, native),
      "-C",
      PREFIX,
      "--strip-components",
      "1",
      "--no-same-owner",
      "--exclude",
      "*/NATIVE-MANIFEST.json",
    ],
    { timeoutMs: 120_000 },
  );
  await installDirectory(LIBEXEC, ROOT_PROGRAM);
  for (const { step, bundled } of HELPERS)
    await installFile(
      join(SHARE, "libexec", bundled),
      join(LIBEXEC, step),
      ROOT_PROGRAM,
    );
  const release = join(founderPaths().releases, version);
  mkdirSync(release, { recursive: true, mode: 0o700 });
  await run("/usr/bin/tar", [
    "-xpzf",
    join(directory, distribution),
    "-C",
    release,
  ]);
}

export const shellQuote = (word: string) =>
  `'${word.replaceAll("'", String.raw`'\''`)}'`;

async function installFakeGh({ repoRoot }: Host): Promise<void> {
  const script = join(repoRoot, "scripts/macos-e2e/lib/fake-gh.ts");
  await installText(
    `#!/bin/sh\nexec ${NODE} ${shellQuote(script)} "$@"\n`,
    join(DRIVERS, "gh"),
    ROOT_PROGRAM,
  );
}

async function createAccounts(
  host: Host,
  users: readonly string[],
): Promise<void> {
  for (const user of users) {
    await createAccount(user, uidOf(host.uids, user));
    await verifyEgressBlocked(host, user);
  }
}

async function configureServices(host: Host, mode: Mode): Promise<void> {
  const { founder, uids } = host;
  await configureSudoers(mode, founder);
  await configureBroker(mode, founder, { controlPlane: true });
  await configureRelay(mode, founder);
  await configureReviewerAndQa({ mode, founder }, uids);
}

async function provisionRuntimeDirectories(): Promise<void> {
  await sudo([
    `${LIBEXEC}/rundir-helper`,
    "--run-dir",
    "/var/run/foreman",
    "--log-dir",
    "/var/log/foreman",
    "--lane-dir",
    "/var/run/foreman/lane",
    "--uid",
    String(process.getuid?.()),
    "--gid",
    String(process.getgid?.()),
  ]);
}

const XML_ESCAPES: Readonly<Record<string, string>> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&apos;",
};

const escapeXml = (text: string) =>
  text.replace(/[&<>"']/g, (character) => XML_ESCAPES[character] ?? "");

const ENVIRONMENT_KEY = "<key>EnvironmentVariables</key>";
const ENVIRONMENT_RE = new RegExp(
  String.raw`(${ENVIRONMENT_KEY}\s*<dict>)((?:\s*<key>[^<]+</key>\s*<string>[^<]*</string>)*)(?=\s*</dict>)`,
);

/**
 * Adds `HOME` to the environment of a launchd property list. launchd starts a GUI job with the home
 * of the login account, where `foremand` would write logs that the CLI does not read.
 */
export function withHome(plist: string, home: string): string {
  const [, opening, variables] = ENVIRONMENT_RE.exec(plist) ?? [];
  if (
    opening === undefined ||
    variables === undefined ||
    plist.split(ENVIRONMENT_KEY).length !== 2 ||
    variables.includes("<key>HOME</key>")
  )
    throw new PublicFailure(
      "The launchd template has no single environment without HOME",
    );
  const entry = `\n        <key>HOME</key>\n        <string>${escapeXml(home)}</string>`;

  return plist.replace(ENVIRONMENT_RE, () => opening + entry + variables);
}

/** Writes the launch agent that `program` renders for itself, for the founder's synthetic home. */
export async function installAgent(
  program = FOREMAND,
  flags: readonly string[] = [],
): Promise<void> {
  const { home, config, agent } = founderPaths();
  const { stdout } = await run(program, [
    "render-launchagent",
    "--home",
    home,
    "--bin",
    program,
    "--config",
    config,
    "--create-log-dir",
    ...flags,
  ]);
  mkdirSync(dirname(agent), { recursive: true, mode: 0o700 });
  await writePrivateFile(agent, withHome(stdout, home));
}

/** Builds a host without `foreman-routed`, with a GitHub sync client but no repository to sync. */
export async function provisionPrimaryOnly(
  host: Host,
  version: string,
): Promise<void> {
  const { founder, group, uids, artifacts, repoRoot } = host;
  await sudo(["/usr/bin/mdutil", "-i", "off", "/System/Volumes/Data"]);
  await installDrivers(join(repoRoot, "scripts/macos-e2e/drivers"));
  await installFakeGh(host);
  await createAccounts(
    host,
    Object.values(USERS).filter((user) => user !== USERS.routed),
  );
  if (await accountExists(USERS.routed))
    throw new PublicFailure("Primary-only provisioning found foreman-routed");
  await installRelease(host, version);
  await configureSharedRoots(founder, group);
  await configureLane("primary");
  await configureBrokerSecrets(artifacts.keys);
  await configureServices(host, "primary-only");
  await configureDiagnostics(founder);
  await configureForemand(uids);
  await provisionRuntimeDirectories();
  await startSidecars(true);
  await installAgent();
  await startForemand();
  await waitForForemand(true);
  host.mode = "primary-only";
}

export async function addRoutedAccount(host: Host): Promise<void> {
  await createAccounts(host, [USERS.routed]);
  await configureLane("routed");
  await configureServices(host, "full");
  await restartSidecars(
    SIDECARS.map(({ name }) => name),
    true,
  );
  await restartForemand();
  await waitForForemand(true);
  host.mode = "full";
}

export async function ensureFullHost(host: Host): Promise<void> {
  if (!host.mode)
    await provisionPrimaryOnly(host, host.artifacts.versions.current);
  if (host.mode !== "full") await addRoutedAccount(host);
}
