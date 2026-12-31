import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { jsonRecord } from "../../distribution/json.ts";
import { rows, type Fields } from "../../packaging/json-fields.ts";
import { accountExists } from "../lib/absence.ts";
import { SIDECARS, USERS } from "../lib/accounts.ts";
import {
  IMPLEMENTER,
  configureForemand,
  installRoles,
  withRestored,
  type Overrides,
} from "../lib/configure.ts";
import { PublicFailure } from "../lib/failure.ts";
import { readGhCalls, setCorruptChecksums } from "../lib/fake-gh.ts";
import { CONTRACT_YAML } from "../lib/fixture.ts";
import { foremanJson, privilegedForeman } from "../lib/foreman.ts";
import type { Host } from "../lib/host.ts";
import {
  acceptsNoVisualQa,
  checkDoctor,
  checkLaneTools,
  inspectInstall,
  waitForPing,
} from "../lib/inspect.ts";
import { writePrivateFile } from "../lib/install.ts";
import { HELPERS, founderPaths } from "../lib/layout.ts";
import { installedDigests } from "../lib/programs.ts";
import { addRoutedAccount, provisionPrimaryOnly } from "../lib/provision.ts";
import {
  explainsRoute,
  type ImplementerEntry,
  type Route,
} from "../lib/routes.ts";
import { restartForemand, runningPid, sidecarPids } from "../lib/services.ts";
import type { Check } from "../lib/summary.ts";
import {
  checkUpgrade,
  expectedCalls,
  stepOf,
  upgrade,
} from "../lib/upgrade.ts";

async function allPids(): Promise<Record<string, number>> {
  const pids = Object.fromEntries(await sidecarPids());

  return { ...pids, foremand: await runningPid("foremand") };
}

const respawned = (
  before: Record<string, number>,
  after: Record<string, number>,
) => Object.keys(before).every((service) => before[service] !== after[service]);

async function convergePrevious(host: Host, check: Check): Promise<void> {
  const { previous } = host.artifacts.versions;
  const phase = "previous";
  await provisionPrimaryOnly(host, previous);
  check(
    `${phase}: primary-only has no ${USERS.routed}`,
    !(await accountExists(USERS.routed)),
  );
  const report = await upgrade(host, previous);
  checkUpgrade(check, phase, {
    report,
    version: previous,
    mode: "converge",
    lanes: ["primary"],
  });
  await inspectInstall(check, phase, { host, version: previous });
  await checkLaneTools(check, phase, { report, lanes: ["primary"] });
  await checkDoctor(check, phase);
}

async function refuseCorruptRelease(host: Host, check: Check): Promise<void> {
  const { previous, current } = host.artifacts.versions;
  const phase = "checksum-failure";
  const before = { pids: await allPids(), programs: installedDigests() };
  setCorruptChecksums(host.gh, [`v${current}`]);
  const report = await upgrade(host, current).finally(() => {
    setCorruptChecksums(host.gh, []);
  });
  check(
    `${phase}: foreman upgrade refuses the release`,
    report.code !== 0 &&
      String(report.output.error).includes("SHA-256 mismatch"),
    report.output,
  );
  check(
    `${phase}: the fake gh served exactly the expected calls`,
    isDeepStrictEqual(report.calls, expectedCalls(current, "install")),
    report.calls,
  );
  const after = { pids: await allPids(), programs: installedDigests() };
  check(
    `${phase}: every service keeps its process and every program its bytes`,
    isDeepStrictEqual(before, after),
    { before, after },
  );
  await inspectInstall(check, phase, { host, version: previous });
  await checkDoctor(check, phase);
}

async function upgradeToCurrent(host: Host, check: Check): Promise<void> {
  const { current } = host.artifacts.versions;
  const phase = "upgrade";
  const before = await allPids();
  const report = await upgrade(host, current);
  checkUpgrade(check, phase, {
    report,
    version: current,
    mode: "install",
    lanes: ["primary"],
  });
  const after = await allPids();
  check(`${phase}: every service has a new process`, respawned(before, after), {
    before,
    after,
  });
  await inspectInstall(check, phase, { host, version: current });
  await checkLaneTools(check, phase, { report, lanes: ["primary"] });
  await checkDoctor(check, phase);
}

async function convergeFull(host: Host, check: Check): Promise<void> {
  const { current } = host.artifacts.versions;
  const phase = "full";
  await addRoutedAccount(host);
  const report = await upgrade(host, current);
  checkUpgrade(check, phase, {
    report,
    version: current,
    mode: "converge",
    lanes: ["primary", "routed"],
  });
  await inspectInstall(check, phase, { host, version: current });
  await checkLaneTools(check, phase, { report, lanes: ["primary", "routed"] });
  await checkDoctor(check, phase);

  const preview = await upgrade(host, current, ["--dry-run"]);
  checkUpgrade(check, "dry-run", {
    report: preview,
    version: current,
    mode: "preview",
    lanes: ["primary", "routed"],
  });
  check(
    "dry-run: the installed release needs no sudo prompt",
    preview.output.target_assets_inspected === true &&
      isDeepStrictEqual(preview.output.sudo_prompts, []),
    preview.output.sudo_prompts,
  );
}

async function forceReinstall(host: Host, check: Check): Promise<void> {
  const { current } = host.artifacts.versions;
  const phase = "forced";
  const before = await allPids();
  const report = await upgrade(host, current, ["--force"]);
  checkUpgrade(check, phase, {
    report,
    version: current,
    mode: "force",
    lanes: ["primary", "routed"],
  });
  const helpers = HELPERS.map(({ step }) => stepOf(report, step));
  check(
    `${phase}: covered-source digests keep both root helpers`,
    helpers.every((step) => step?.detail.includes("already current") === true),
    helpers,
  );
  const restarts = SIDECARS.map(({ name }) =>
    stepOf(report, `service-${name}`),
  );
  check(
    `${phase}: the sidecars restart over IPC without sudo`,
    restarts.every(
      (step) =>
        step?.detail.startsWith("restarted ") === true &&
        !step.detail.includes("with sudo"),
    ),
    restarts,
  );
  const after = await allPids();
  check(`${phase}: every service has a new process`, respawned(before, after), {
    before,
    after,
  });
  await inspectInstall(check, phase, { host, version: current });
  await checkDoctor(check, phase);
}

async function runBackendOnly(host: Host, check: Check): Promise<void> {
  const apply = async (overrides: Overrides) => {
    await configureForemand(host.uids, overrides);
    await restartForemand();
    await waitForPing();
  };

  await withRestored(async () => {
    await apply({ disable_visual_qa: true });
    const report = await checkDoctor(check, "backend-only");
    check(
      "backend-only: the doctor accepts that Visual QA is disabled",
      acceptsNoVisualQa(report),
      report.checks,
    );
  }, [() => apply({})]);
}

const claude = { ...IMPLEMENTER, harness: "claude" };
const codex = { model: "gpt-6.1-sol", effort: "medium", harness: "codex" };

async function explainRoute(file: string, route: Route): Promise<Fields[]> {
  const report = await foremanJson([
    "config",
    "--file",
    file,
    "--explain",
    ...(route === "default" ? [] : ["--route", route]),
  ]);

  return rows(report, "rows");
}

async function checkRoutes(
  check: Check,
  phase: string,
  { file, entries }: { file: string; entries: ImplementerEntry[] },
): Promise<void> {
  const shown = await foremanJson(["roles", "show"]);
  check(
    `${phase}: foreman roles show lists the implementers`,
    isDeepStrictEqual(
      jsonRecord(shown.implementer_harnesses),
      Object.fromEntries(entries.map((entry) => [entry.harness, entry])),
    ),
    shown.implementer_harnesses,
  );
  for (const route of ["default", "claude", "codex"] as const) {
    const explained = await explainRoute(file, route);
    check(
      `${phase}: foreman config explains the ${route} route`,
      explainsRoute(explained, route, entries),
      explained,
    );
  }
}

async function resolveRoles(check: Check): Promise<void> {
  const file = join(founderPaths().home, "foreman.yml");
  await writePrivateFile(file, CONTRACT_YAML);
  await checkRoutes(check, "roles", { file, entries: [claude] });
  await withRestored(async () => {
    const { code, output } = await privilegedForeman([
      "roles",
      "set",
      "implementer",
      "--model",
      codex.model,
      "--effort",
      codex.effort,
    ]);
    check(
      "roles: the root helper writes the codex implementer",
      code === 0 && output.harness === codex.harness && output.revision === 2,
      output,
    );
    await checkRoutes(check, "roles-set", { file, entries: [claude, codex] });
  }, [() => installRoles()]);
  await checkRoutes(check, "roles-restored", { file, entries: [claude] });
}

export async function provisionAndUpgrade(
  host: Host,
  check: Check,
): Promise<void> {
  if (host.mode)
    throw new PublicFailure("The upgrade scenario needs an empty host");
  await convergePrevious(host, check);
  await refuseCorruptRelease(host, check);
  await upgradeToCurrent(host, check);
  await convergeFull(host, check);
  await forceReinstall(host, check);
  await runBackendOnly(host, check);
  await resolveRoles(check);
  const refused = readGhCalls(host.gh).filter(
    ({ command }) => command === "refused",
  );
  check("the fake gh refused no command", refused.length === 0, refused);
}
