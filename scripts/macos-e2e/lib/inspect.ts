import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { jsonRecord } from "../../distribution/json.ts";
import { list, rows, type Fields } from "../../packaging/json-fields.ts";
import {
  SIDECARS,
  USERS,
  homeOf,
  uidOf,
  type LaneAccount,
  type Sidecar,
} from "./accounts.ts";
import { SYSTEM_PATH } from "./environment.ts";
import { PRESSURE_WAIT, privilegedForeman, foremanJson } from "./foreman.ts";
import { PublicFailure } from "./failure.ts";
import type { Host } from "./host.ts";
import {
  HELPERS,
  LIBEXEC,
  LOG_DIR,
  RUN_DIR,
  SHARE,
  daemonPlist,
  founderPaths,
} from "./layout.ts";
import { nullUnlessViolation } from "./schema-guard.ts";
import {
  asUser,
  run,
  runJson,
  sudo,
  until,
  type Clock,
  type Executor,
} from "./process.ts";
import { changedPrograms } from "./programs.ts";
import {
  foremandLeaks,
  launchdState,
  processOwner,
  runningPid,
} from "./services.ts";
import type { Check } from "./summary.ts";
import { stepOf, type UpgradeReport } from "./upgrade.ts";

const STANDARD_PATH = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin";

const readPlist = (path: string) =>
  runJson("/usr/bin/plutil", ["-convert", "json", "-o", "-", path]);

async function ownership(path: string): Promise<string> {
  const args = ["/usr/bin/stat", "-f", "%Su:%Sg %Lp", path];

  return (await sudo(args)).stdout.trim();
}

const isRunning = (state = "") => /^\s*state = running$/m.test(state);

const pathOf = (plist: Fields) =>
  plist.EnvironmentVariables === undefined
    ? undefined
    : jsonRecord(plist.EnvironmentVariables).PATH;

async function inspectSidecar(
  check: Check,
  phase: string,
  { sidecar, uid }: { sidecar: Sidecar; uid: number },
): Promise<void> {
  const { name, user, runDir } = sidecar;
  const plist = await readPlist(daemonPlist(name));
  const inheritsPath = name !== "brokerd" && name !== "relayd";
  check(
    `${phase}: ${name} has the shipped launchd settings`,
    plist.ProcessType === "Standard" &&
      plist.UserName === user &&
      plist.ThrottleInterval === 2 &&
      plist.SessionCreate === (name === "diagd" ? true : undefined) &&
      pathOf(plist) === (inheritsPath ? STANDARD_PATH : undefined),
    plist,
  );
  const running = isRunning(await launchdState(name));
  const owner = await processOwner(await runningPid(name));
  check(
    `${phase}: ${name} runs as ${user} and not as root`,
    running && owner === uid && owner !== 0,
    { running, owner, uid },
  );
  const directories = [
    await ownership(join(RUN_DIR, runDir)),
    await ownership(join(LOG_DIR, name)),
  ];
  check(
    `${phase}: ${name} owns its runtime and private log directories`,
    isDeepStrictEqual(
      directories.map((entry) => entry.replace(/:\S+/, "")),
      [`${user} 755`, `${user} 700`],
    ),
    directories,
  );
}

async function inspectHelpers(check: Check, phase: string): Promise<void> {
  const digest = async (path: string) =>
    (await run(path, ["--source-digest"])).stdout.trim();

  for (const { step, bundled } of HELPERS) {
    const installed = join(LIBEXEC, step);
    const owner = await ownership(installed);
    const [actual, expected] = [
      await digest(installed),
      await digest(join(SHARE, "libexec", bundled)),
    ];
    check(
      `${phase}: ${step} is root-owned and matches the installed release`,
      owner === "root:wheel 755" &&
        /^[0-9a-f]{64}$/.test(actual) &&
        actual === expected,
      { owner, matches: actual === expected },
    );
  }
  const plist = await readPlist(daemonPlist("rundir"));
  const owner = await ownership(daemonPlist("rundir"));
  check(
    `${phase}: the boot job runs the root-owned rundir helper`,
    owner === "root:wheel 644" &&
      plist.RunAtLoad === true &&
      list(plist, "ProgramArguments")[0] === `${LIBEXEC}/rundir-helper`,
    { owner, plist },
  );
}

/** Also works while `foreman status` reports settings that its schema does not know. */
export const waitForPing = (
  execute?: Executor,
  clock?: Clock,
): Promise<Fields> =>
  until(
    "foremand to answer a ping",
    async (timeoutMs) => {
      const reply = foremanJson(["ping"], { execute, timeoutMs });
      const pong = await reply.catch(nullUnlessViolation);

      return typeof pong?.version === "string" && pong;
    },
    { clock },
  );

async function inspectVersions(
  check: Check,
  phase: string,
  version: string,
): Promise<void> {
  const cli = await foremanJson(["--version"]);
  const daemon = await foremanJson(["ping"]);
  check(
    `${phase}: the CLI and the running foremand are ${version}`,
    cli.version === version && daemon.version === version,
    { cli: cli.version, daemon: daemon.version },
  );
}

export async function inspectInstall(
  check: Check,
  phase: string,
  { host, version }: { host: Host; version: string },
): Promise<void> {
  await inspectVersions(check, phase, version);
  for (const sidecar of SIDECARS)
    await inspectSidecar(check, phase, {
      sidecar,
      uid: uidOf(host.uids, sidecar.user),
    });
  const agent = await readPlist(founderPaths().agent);
  const owner = await processOwner(await runningPid("foremand"));
  check(
    `${phase}: foremand is an interactive agent of the founder`,
    agent.ProcessType === "Interactive" &&
      owner === process.getuid?.() &&
      isRunning(await launchdState("foremand")),
    { type: agent.ProcessType, owner },
  );
  const leaks = await foremandLeaks();
  check(
    `${phase}: foremand inherits no listed credential or proxy`,
    leaks.length === 0,
    leaks,
  );
  await inspectHelpers(check, phase);
  const changed = await changedPrograms(host, version);
  check(
    `${phase}: the installed programs are the files of the release`,
    changed.length === 0,
    changed,
  );
  const notices = await ownership(join(SHARE, "THIRD_PARTY_NOTICES.md"));
  check(
    `${phase}: the third-party notices are installed`,
    notices.endsWith(" 644"),
    notices,
  );
}

const DOCTOR_CHECKS = [
  "github_sync",
  "spotlight_indexing",
  "lane_pair",
  "lane_gh_wrapper",
  "lane_root_access",
  "macos_seatbelt",
];

/** Every check that `foreman doctor` can report. Public output names no other. */
const PUBLIC_CHECKS: readonly unknown[] = [
  ...DOCTOR_CHECKS,
  "cow_storage",
  "foremand_lane_socket",
  "foremand_socket",
  "host_pressure_and_governor",
  "lane_caches",
  "launchd_process_type",
  "leftover_role_keys",
  "providers_file",
  "recent_launch_failures",
  "roles_file",
  "run_dir",
  "rundir",
  "sidecar_broker",
  "sidecar_diag",
  "sidecar_launchd",
  "sidecar_qa_founder",
  "sidecar_qa_lane",
  "sidecar_relay",
  "sidecar_reviewer",
  "tailscale_funnel",
  "visual_qa",
];
const PUBLIC_STATUSES: readonly unknown[] = ["pass", "warn", "fail", "skip"];

const publicToken = (known: readonly unknown[], value: unknown) =>
  known.includes(value) ? String(value) : "unknown";

const describeChecks = (checks: readonly Fields[]) =>
  checks
    .map(
      ({ name, status }) =>
        `${publicToken(PUBLIC_CHECKS, name)}=${publicToken(PUBLIC_STATUSES, status)}`,
    )
    .join(", ");

/** The required checks that did not pass. A check that the doctor did not report has no status. */
const unmetChecks = (checks: readonly Fields[]): Fields[] =>
  DOCTOR_CHECKS.filter(
    (name) =>
      !checks.some((entry) => entry.name === name && entry.status === "pass"),
  ).map((name) => checks.find((entry) => entry.name === name) ?? { name });

export interface DoctorReport {
  passed: boolean;
  checks: Fields[];
  findings: Fields[];
  /** Public. Names what kept the strict mode from passing. */
  reason: string;
}

async function runDoctor(
  timeoutMs: number,
  execute?: Executor,
): Promise<DoctorReport> {
  const { code, output } = await privilegedForeman(
    ["doctor", "--strict", "--skip-tailscale"],
    { execute, timeoutMs },
  );

  const checks = rows(output, "checks");
  const findings = checks.filter(
    ({ status }) => status !== "pass" && status !== "skip",
  );

  return {
    passed: code === 0 && output.ok === true && output.strict === true,
    checks,
    findings,
    reason: describeChecks([...new Set([...findings, ...unmetChecks(checks)])]),
  };
}

/** Whether a passing report accepts that this host runs without Visual QA and skips its sockets. */
export function acceptsNoVisualQa({ passed, checks }: DoctorReport): boolean {
  const statusOf = (wanted: string) =>
    checks.flatMap(({ name, status }) => (name === wanted ? [status] : []));

  const names = ["visual_qa", "sidecar_qa_lane", "sidecar_qa_founder"];
  const expected = [["pass"], ["skip"], ["skip"]];

  return passed && isDeepStrictEqual(names.map(statusOf), expected);
}

/** Critical pressure can starve the Spotlight probe past its timeout, which the doctor reports as a skip. */
const onlyPressure = ({ checks, findings }: DoctorReport) =>
  findings.length > 0 &&
  findings.every(({ name }) => name === "host_pressure_and_governor") &&
  unmetChecks(checks).every(
    ({ name, status }) => name === "spotlight_indexing" && status === "skip",
  );

/** Adds `reason` to the public message of a failed check, but not to its assertion ID. */
function checkWithReason(
  check: Check,
  id: string,
  { ok, detail, reason }: { ok: boolean; detail: unknown; reason: string },
): void {
  try {
    check(id, ok, detail);
  } catch (error) {
    if (!(error instanceof PublicFailure) || reason === "") throw error;
    throw new PublicFailure(`${error.message} (${reason})`, { cause: error });
  }
}

/** Checks the last report of the doctor and returns it. */
export async function checkDoctor(
  check: Check,
  phase: string,
  { execute, clock }: { execute?: Executor; clock?: Clock } = {},
): Promise<DoctorReport> {
  let report: DoctorReport = {
    passed: false,
    checks: [],
    findings: [],
    reason: "doctor-command-failed",
  };
  let error: string | undefined;
  let ended: string | undefined;

  const isPassing = () =>
    report.passed && unmetChecks(report.checks).length === 0;

  const attempt = async (timeoutMs: number) => {
    try {
      report = await runDoctor(timeoutMs, execute);
    } catch (failure) {
      error = String(failure);

      return false;
    }

    return true;
  };

  const poll = async (
    isSettled: () => boolean,
    wait?: typeof PRESSURE_WAIT,
  ) => {
    ended = undefined;
    await until(
      "the strict doctor to pass",
      async (timeoutMs) => (await attempt(timeoutMs)) && isSettled(),
      { ...wait, clock },
    ).catch((failure: unknown) => {
      ended = String(failure);
    });
  };

  await poll(isPassing);
  if (onlyPressure(report)) {
    await sudo(["/usr/sbin/purge"], { execute, allowFailure: true }).catch(
      () => null,
    );
    await poll(() => !onlyPressure(report), PRESSURE_WAIT);
  }
  const { passed, checks, findings, reason } = report;
  checkWithReason(check, `${phase}: foreman doctor --strict passes`, {
    ok: passed,
    detail: { ended, error, findings },
    reason,
  });
  const unmet = unmetChecks(checks);
  checkWithReason(check, `${phase}: the doctor ran every macOS check`, {
    ok: unmet.length === 0,
    detail: { ended, error, unmet: unmet.map(({ name }) => name) },
    reason: describeChecks(unmet),
  });

  return report;
}

export async function checkLaneTools(
  check: Check,
  phase: string,
  { report, lanes }: { report: UpgradeReport; lanes: readonly LaneAccount[] },
): Promise<void> {
  for (const lane of lanes) {
    const user = USERS[lane];
    const wrapper = `${homeOf(user)}/.local/bin`;
    const path = `PATH=${wrapper}:${SYSTEM_PATH}`;
    const { stdout } = await asUser(user, [path, "/usr/bin/which", "gh"]);
    check(
      `${phase}: ${user} has Pair and the scoped gh wrapper`,
      stepOf(report, `plugin-claude@${user}`)?.status === "ok" &&
        stepOf(report, `gh-wrapper@${user}`)?.status === "ok" &&
        stdout.trim() === `${wrapper}/gh`,
      stdout,
    );
  }
}
