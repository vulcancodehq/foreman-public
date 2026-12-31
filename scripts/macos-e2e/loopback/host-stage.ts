import { constants, cpSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { rows, type Fields } from "../../packaging/json-fields.ts";
import { pathExists } from "../lib/absence.ts";
import { SIDECARS, USERS, homeOf } from "../lib/accounts.ts";
import {
  RESTORING,
  WEBHOOK_SECRET,
  configureBroker,
  configureDiagnostics,
  configureForemand,
  configureRelay,
  configureReviewerAndQa,
  installProviders,
  installRelay,
  installRoles,
  removeProviders,
  withRestored,
  type Overrides,
} from "../lib/configure.ts";
import { PublicFailure } from "../lib/failure.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import {
  founderRpc,
  foremanJson,
  privilegedForeman,
  waitForForemand,
} from "../lib/foreman.ts";
import { verifyLowPort, type Host } from "../lib/host.ts";
import { waitForPing } from "../lib/inspect.ts";
import {
  ROOT_FILE,
  ROOT_PROGRAM,
  installDirectory,
  installFile,
  installText,
} from "../lib/install.ts";
import {
  DIAGNOSTIC_SOURCE,
  DRIVERS,
  FOREMAN,
  NODE,
  PAIR,
  PREFIX,
  RUN_DIR,
  SHARE,
  SHARED,
  WEBHOOK_PORT,
  daemonPlist,
  founderPaths,
  labelOf,
} from "../lib/layout.ts";
import type { LoopbackArtifacts } from "../lib/prepared.ts";
import { asUser, isGone, processGroup, sudo } from "../lib/process.ts";
import { ensureFullHost, installAgent } from "../lib/provision.ts";
import {
  capabilityFile,
  discardCapability,
  registerCheckout,
  runProbes,
  settledRevocation,
  takeCapability,
  withCleanup,
} from "../lib/repository.ts";
import { fenced } from "../lib/seatbelt.ts";
import {
  bootOut,
  crashForemand,
  restartForemand,
  restartSidecars,
  startForemand,
  waitForSidecar,
  withFencedCompanion,
} from "../lib/services.ts";
import type { FakeGithub } from "./fake-github.ts";
import { startFixtureGithub } from "./fixture-github.ts";
import { LOOPBACK_CONTRACT } from "./fixture-repository.ts";
import { playwrightPaths } from "./playwright.ts";
import { E2E_HOSTS } from "./prepare-loopback.ts";
import type { Stage } from "./stage.ts";

/** Founder-owned and readable by every account, as a Git server's data would be. */
const FIXTURE_ROOT = join(DIAGNOSTIC_SOURCE, "loopback");
const PLAYWRIGHT_ROOT = "/Library/ForemanE2E/playwright";
/** Fresh mirrors, because the stock suite registers the same repository from another source. */
const MIRRORS = join(SHARED, "loopback-git");
const QA_DATABASE = join(homeOf(USERS.qa), ".local/state/foreman-qad/qad.db");
const TEARDOWN = { uninterruptible: true, timeoutMs: 75_000 } as const;

const wrapper = (script: string, args: readonly string[] = []) =>
  `#!/bin/sh\nexec ${[NODE, `${DRIVERS}/${script}.ts`, ...args].join(" ")} "$@"\n`;

async function installPrograms(
  { repoRoot }: Host,
  { hosts, playwright }: LoopbackArtifacts,
): Promise<void> {
  for (const name of E2E_HOSTS)
    await installFile(join(hosts, name), join(DRIVERS, name), ROOT_PROGRAM);
  await installFile(
    join(repoRoot, "scripts/macos-e2e/loopback/relay-gh.ts"),
    join(DRIVERS, "relay-gh.ts"),
    ROOT_FILE,
  );
  for (const name of ["scripted-reviewer", "scripted-vision"])
    await installText(wrapper(name), join(DRIVERS, name), ROOT_PROGRAM);
  await installDirectory(dirname(PLAYWRIGHT_ROOT), ROOT_PROGRAM);
  // A copy by root belongs to root, which `foreman-diagd` demands of its browser.
  await sudo(["/bin/cp", "-R", "--", playwright, PLAYWRIGHT_ROOT], {
    timeoutMs: 180_000,
  });
  await sudo(["/bin/chmod", "-R", "--", "go-w,a+rX", PLAYWRIGHT_ROOT], {
    timeoutMs: 60_000,
  });
}

async function copyRepositories(
  { founder, group }: Host,
  { product, evidence }: LoopbackArtifacts,
) {
  const own = { owner: founder, group, mode: "0755" };
  await installDirectory(DIAGNOSTIC_SOURCE, own);
  await installDirectory(FIXTURE_ROOT, own);
  await installDirectory(MIRRORS, { ...own, mode: "0700" });
  const copies = {
    product: join(FIXTURE_ROOT, "origin.git"),
    evidence: join(FIXTURE_ROOT, "evidence.git"),
  };
  const copy = { recursive: true, mode: constants.COPYFILE_FICLONE };
  cpSync(product, copies.product, copy);
  cpSync(evidence, copies.evidence, copy);

  return copies;
}

/** Replaces the program of a launchd property list and keeps its arguments. */
export function withProgram(
  plist: string,
  { from, to }: { from: string; to: string },
): string {
  const parts = plist.split(`<string>${from}</string>`);
  if (parts.length !== 2)
    throw new PublicFailure("The launchd template names no single program");

  return parts.join(`<string>${to}</string>`);
}

/** Starts the synthetic broker under the launchd label and account of the production one. */
async function swapBroker(host: Host): Promise<void> {
  await bootOut("foremand", TEARDOWN);
  await bootOut("brokerd", TEARDOWN);
  await configureBroker("full", host.founder, { controlPlane: true });
  const template = join(SHARE, "launchd", `${labelOf("brokerd")}.plist`);
  const plist = daemonPlist("brokerd");
  await installText(
    withProgram(readFileSync(template, "utf8"), {
      from: `${PREFIX}/bin/foreman-brokerd`,
      to: join(DRIVERS, "foreman-e2e-brokerd"),
    }),
    plist,
    ROOT_FILE,
  );
  await sudo(["/bin/launchctl", "bootstrap", "system", plist]);
  const [broker] = SIDECARS;
  if (broker?.name !== "brokerd")
    throw new PublicFailure("The broker is not the first sidecar");
  await waitForSidecar(broker, true);
}

const relayOverrides = (api: string): Overrides => ({
  api_base_url: api,
  gh_bin: join(DRIVERS, "relay-gh"),
});

async function pointSidecarsAt(host: Host, api: string): Promise<void> {
  const { founder, uids } = host;
  await installText(
    wrapper("relay-gh", [api, FIXTURE_REPO]),
    join(DRIVERS, "relay-gh"),
    ROOT_PROGRAM,
  );
  await configureRelay("full", founder, relayOverrides(api));
  await configureReviewerAndQa({ mode: "full", founder }, uids, {
    reviewer: {
      api_base_url: api,
      git_base_url: api,
      backend_command: join(DRIVERS, "scripted-reviewer"),
      review_mode: "auto",
      auto_split_risk_floors: false,
    },
    qa: {
      api_base_url: api,
      vision_command: join(DRIVERS, "scripted-vision"),
    },
  });
  const paths = playwrightPaths(PLAYWRIGHT_ROOT);
  await configureDiagnostics(founder, {
    playwright_package_path: paths.package,
    playwright_browsers_path: paths.browsers,
  });
  await restartSidecars(["relayd", "reviewerd", "qad", "diagd"], true);
}

async function configureLoopbackForemand(
  { uids }: Pick<Host, "uids">,
  overrides: Overrides = {},
): Promise<void> {
  const { database } = founderPaths();
  await configureForemand(uids, {
    db_path: join(dirname(database), "loopback.db"),
    mirrors_root: MIRRORS,
    bases_root: MIRRORS,
    sync_tick_secs: 3,
    webhook: {
      bind_addr: `127.0.0.1:${String(WEBHOOK_PORT)}`,
      secret: WEBHOOK_SECRET,
      catchup_silence_secs: 8,
    },
    ...overrides,
  });
}

const SERVICES = {
  installRelay,
  bootOut,
  restartRelay: () => restartSidecars(["relayd"], true),
  restartForemand: async ({ disable_auto_merge: prOnly }: Overrides) => {
    await restartForemand();
    await (prOnly === true ? waitForPing() : waitForForemand(true));
  },
};

/** Changes the settings of running services for `work`, and leaves no service with them. */
export function temporarySettings(
  { founder, uids }: Pick<Host, "founder" | "uids">,
  { origin, webhooks }: Pick<FakeGithub, "origin" | "webhooks">,
  services = SERVICES,
): Pick<Stage, "withForemand" | "withPrOnly"> {
  const applyRelay = async (overrides: Overrides) => {
    const relay = { ...relayOverrides(origin), ...overrides };
    await services.installRelay({ mode: "full", founder }, relay);
    await services.restartRelay();
  };

  /** Declares the webhooks that `foremand` misses while it restarts. A poll finds what they told. */
  const apply = async (overrides: Overrides) => {
    await configureLoopbackForemand({ uids }, overrides);
    await webhooks.withhold(() => services.restartForemand(overrides));
  };

  /** Stops a service that it cannot restart, because an interruption refuses every restart. */
  const orStop = (service: string, restored: Promise<void>) =>
    restored.catch(async (error: unknown) => {
      await services.bootOut(service, RESTORING);
      throw error;
    });

  const restoreForemand = () => orStop("foremand", apply({}));

  return {
    withForemand: (overrides, work) =>
      withRestored(async () => {
        await apply(overrides);

        return work();
      }, [restoreForemand]),
    // The relay comes first, because `foremand` launches no lane until the relay confirms the mode.
    withPrOnly: (work) =>
      withRestored(async () => {
        await applyRelay({ pr_only: true });
        await apply({ disable_auto_merge: true });

        return work();
      }, [restoreForemand, () => orStop("relayd", applyRelay({}))]),
  };
}

async function startLoopbackForemand(host: Host, api: string): Promise<void> {
  await configureLoopbackForemand(host);
  const program = join(DRIVERS, "foreman-e2e-foremand");
  await installAgent(program, ["--github-api-base", api]);
  await startForemand();
  await waitForForemand(true);
}

const cliJson = async (
  program: string,
  args: readonly string[],
  allowFailure = false,
): Promise<Fields> => {
  const { stdout } = await fenced([program, ...args, "--json"], {
    timeoutMs: 90_000,
    allowFailure,
  });

  return jsonRecord(JSON.parse(stdout));
};

async function watchEvents(since: number): Promise<Fields[]> {
  const window = ["--batch-ms", "0", "--max-wait-secs", "1", "--json"];
  const command = [FOREMAN, "events", FIXTURE_REPO, "--since", String(since)];
  const { stdout } = await fenced([...command, ...window]);

  return stdout
    .split("\n")
    .filter(Boolean)
    .map((line) => {
      const { seq, event } = jsonRecord(JSON.parse(line));

      return { seq, ...jsonRecord(event) };
    });
}

/** Reads as the QA account, because root would leave files that `foreman-qad` cannot open. */
async function readQa(table: string, [pull, head]: [number, string]) {
  if (!Number.isSafeInteger(pull) || !/^[0-9a-f]{40}$/.test(head))
    throw new PublicFailure("A QA record needs a pull request and a commit");
  const query = `SELECT * FROM ${table} WHERE pr = ${String(pull)} AND head_sha = '${head}' ORDER BY ${table === "qa_runs" ? "ended_at DESC" : "started_at_ms"}`;
  const reader = ["/usr/bin/sqlite3", "-readonly", "-json", QA_DATABASE];
  const { stdout } = await asUser(USERS.qa, [...reader, query]);
  // `sqlite3 -json` prints nothing for an empty result.
  const records: unknown = JSON.parse(stdout.trim() || "[]");

  return rows({ records }, "records");
}

async function readQaRun(pull: number, head: string): Promise<Fields> {
  const [run] = await readQa("qa_runs", [pull, head]);
  if (!run) throw new PublicFailure("foreman-qad stored no run");

  return run;
}

const hostStage = (host: Host, github: FakeGithub, headSha: string): Stage => ({
  github,
  headSha,
  mirror: join(MIRRORS, "mirrors", `${FIXTURE_REPO}.git`),
  foreman: foremanJson,
  pair: (args, options) => cliJson(PAIR, args, options?.allowFailure),
  exitCode: async (args) => {
    const command = [FOREMAN, ...args, "--json"];
    const options = { timeoutMs: 90_000, allowFailure: true };

    return (await fenced(command, options)).code;
  },
  withCompanion: withFencedCompanion,
  events: watchEvents,
  laneEnvironment: (account) => [
    `FOREMAN_E2E_CAPABILITY_FILE=${capabilityFile(account)}`,
  ],
  touch: async (account, path) => {
    await asUser(USERS[account], ["/usr/bin/touch", path]);
  },
  exists: pathExists,
  marker: async ({ account, workspace }, name) => {
    const { code, stdout } = await asUser(
      USERS[account],
      ["/bin/cat", `${workspace}/.foreman-e2e-${name}.json`],
      { allowFailure: true },
    );
    const marker: unknown = code === 0 ? JSON.parse(stdout) : null;

    return isRecord(marker) ? marker : null;
  },
  settledRevocation: (account, capability) =>
    settledRevocation(account, capability),
  probe: (account, args, input) => runProbes(account, args, { input }),
  takeCapability: (account) => takeCapability(account),
  discardCapability: (account) => discardCapability(account),
  ownership: async (path) =>
    (await sudo(["/usr/bin/stat", "-f", "%Su %Lp %HT", path])).stdout.trim(),
  diagnose: (op, params) =>
    founderRpc(join(RUN_DIR, "diag/diag.sock"), op, params),
  privileged: async (args) => {
    const { code, output } = await privilegedForeman(args);
    if (code !== 0) throw new PublicFailure("A privileged command failed");

    return output;
  },
  withProviders: (work) =>
    withRestored(async () => {
      await installProviders();

      return work();
    }, [() => installRoles(), () => removeProviders()]),
  ...temporarySettings(host, github),
  killForemand: async () => {
    const pids = await crashForemand();
    await waitForForemand(true);

    return pids;
  },
  qaRun: readQaRun,
  qaAssessments: (...head) => readQa("qa_assessments", head),
  processGroup,
  isGone,
});

/** Swaps the two loopback hosts in, points the stock sidecars at the fake GitHub and registers it. */
async function openStage(host: Host): Promise<Stage> {
  const { loopback } = host.artifacts;
  if (!loopback)
    throw new PublicFailure("The artifacts hold no loopback fixtures");
  await ensureFullHost(host);
  await installPrograms(host, loopback);
  const { product, evidence } = await copyRepositories(host, loopback);
  const github = await startFixtureGithub({
    product,
    evidence,
    webhook: {
      url: `http://127.0.0.1:${String(WEBHOOK_PORT)}/foreman/webhooks`,
      secret: WEBHOOK_SECRET,
    },
  });
  host.closeLoopback = () =>
    withCleanup(
      () => github.close(),
      async () => {
        for (const account of ["primary", "routed"] as const)
          await discardCapability(account);
      },
    );
  const { origin } = github;
  await verifyLowPort(host, Number(new URL(origin).port));
  await swapBroker(host);
  await pointSidecarsAt(host, origin);
  await startLoopbackForemand(host, origin);
  await registerCheckout({
    checkout: product,
    headSha: loopback.headSha,
    contract: LOOPBACK_CONTRACT,
  });
  github.resumeWebhooks();

  return hostStage(host, github, loopback.headSha);
}

const stages = new WeakMap<Host, Promise<Stage>>();

/** The scenarios share one stage, so the swap runs once. */
export function loopbackStage(host: Host): Promise<Stage> {
  const stage = stages.get(host) ?? openStage(host);
  stages.set(host, stage);

  return stage;
}
