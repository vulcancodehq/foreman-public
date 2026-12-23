import { spawnSync } from "node:child_process";
import { PublicFailure } from "./failure.ts";

export const OPT_IN = "FOREMAN_MACOS_E2E_DISPOSABLE_HOST";
const MINIMUM_MACOS = 15;

export interface HostFacts {
  platform: string;
  arch: string;
  uid: number | undefined;
  env: Readonly<Record<string, string | undefined>>;
  macosVersion: () => string;
  passwordlessSudo: () => boolean;
  guiDomain: (uid: number) => boolean;
}

const succeeds = (program: string, args: string[]) =>
  spawnSync(program, args, { stdio: "ignore" }).status === 0;

export function currentHost(): HostFacts {
  return {
    platform: process.platform,
    arch: process.arch,
    uid: process.getuid?.(),
    env: process.env,
    macosVersion: () =>
      spawnSync("/usr/bin/sw_vers", ["-productVersion"], { encoding: "utf8" })
        .stdout,
    passwordlessSudo: () => succeeds("/usr/bin/sudo", ["-n", "/usr/bin/true"]),
    guiDomain: (uid) =>
      succeeds("/bin/launchctl", ["print", `gui/${String(uid)}`]),
  };
}

function declaredRefusals({ platform, arch, uid, env }: HostFacts): string[] {
  const requirements: [boolean, string][] = [
    [platform === "darwin" && arch === "arm64", "an arm64 macOS host"],
    [env.GITHUB_ACTIONS === "true", "GITHUB_ACTIONS=true"],
    [
      env.RUNNER_ENVIRONMENT === "github-hosted",
      "RUNNER_ENVIRONMENT=github-hosted",
    ],
    [env[OPT_IN] === "1", `${OPT_IN}=1`],
    [uid !== undefined && uid > 0, "a non-root founder account"],
  ];

  return requirements.flatMap(([met, needed]) => (met ? [] : [needed]));
}

function probedRefusals(host: HostFacts, uid: number): string[] {
  const major = Number.parseInt(host.macosVersion(), 10);
  if (!(major >= MINIMUM_MACOS))
    return [`macOS ${String(MINIMUM_MACOS)} or later`];

  return [
    ...(host.passwordlessSudo() ? [] : ["passwordless sudo"]),
    ...(host.guiDomain(uid) ? [] : [`a live gui/${String(uid)} domain`]),
  ];
}

/** Refuses every host except an opted-in disposable runner, before running any probe on it. */
export function assertDisposableMacOSRunner(host: HostFacts): void {
  const declared = declaredRefusals(host);
  const refusals =
    declared.length > 0 || host.uid === undefined
      ? declared
      : probedRefusals(host, host.uid);
  if (refusals.length > 0)
    throw new PublicFailure(
      `Refusing to change this host. The macOS E2E suite requires ${refusals.join(", ")}`,
    );
}
