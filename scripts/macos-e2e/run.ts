/**
 * Runs the stock release binaries on a disposable macOS host.
 *
 *   run.ts prepare --artifacts <dir>                          builds fixtures; may use the network
 *   run.ts run --artifacts <dir> --home <dir> --summary <file> [--scenario <id>]...
 *   run.ts all --artifacts <dir> --home <dir> --summary <file> [--scenario <id>]...
 */
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { USERS } from "./lib/accounts.ts";
import { enterOfflineEnvironment } from "./lib/environment.ts";
import {
  PublicFailure,
  keepDiagnosticsIn,
  publicMessage,
} from "./lib/failure.ts";
import { assertDisposableMacOSRunner, currentHost } from "./lib/host-guard.ts";
import { openHost, type Host } from "./lib/host.ts";
import { openArtifacts } from "./lib/prepared.ts";
import { prepareArtifacts } from "./lib/prepare.ts";
import { assertPristineHost } from "./lib/pristine.ts";
import { interruptCommands } from "./lib/process.ts";
import { quiesceHost } from "./lib/quiesce.ts";
import {
  emptySummary,
  recordScenario,
  type Check,
  type RunSummary,
} from "./lib/summary.ts";
import { supervise } from "./lib/supervise.ts";
import { negativeSecurityIsolation } from "./scenarios/negative-security-isolation.ts";
import { processLifecycle } from "./scenarios/process-lifecycle.ts";
import { provisionAndUpgrade } from "./scenarios/provision-and-upgrade.ts";

/** In run order: the upgrade scenario needs a host that no other scenario has provisioned. */
export const SCENARIOS: ReadonlyMap<
  string,
  (host: Host, check: Check) => Promise<void>
> = new Map([
  ["stock-provision-and-upgrade", provisionAndUpgrade],
  ["stock-negative-security-isolation", negativeSecurityIsolation],
  ["stock-apfs-git-process-lifecycle", processLifecycle],
]);

export function planScenarios(requested: readonly string[]): string[] {
  if (requested.some((id) => !SCENARIOS.has(id)))
    throw new PublicFailure("An unknown scenario is requested");
  if (new Set(requested).size !== requested.length)
    throw new PublicFailure("A scenario is requested more than once");

  return [...SCENARIOS.keys()].filter(
    (id) => requested.length === 0 || requested.includes(id),
  );
}

const repoRoot = resolve(import.meta.dirname, "../..");
let interrupted = false;

const report = (message: string) => {
  console.error(`macos-e2e: ${message}`);
};

async function runScenarios(
  host: Host,
  planned: readonly string[],
  summary: RunSummary,
): Promise<void> {
  for (const id of planned) {
    const scenario = SCENARIOS.get(id);
    if (!scenario) throw new PublicFailure("An unknown scenario is planned");
    report(`running ${id}`);
    const result = await recordScenario(
      id,
      async (check) => {
        await scenario(host, check);
        await host.fence.assertQuiet(`during ${id}`);
        check("offline: PF blocked no unexpected packet", true);
      },
      report,
    );
    summary.scenarios.push(result);
    if (result.status === "failed") return;
  }
}

async function runOffline(
  options: { artifacts: string; home: string; summary: string },
  planned: readonly string[],
): Promise<string[]> {
  await assertPristineHost();
  const artifacts = openArtifacts(options.artifacts);
  mkdirSync(options.home, { mode: 0o700 });
  keepDiagnosticsIn(join(options.home, "diagnostics.ndjson"));
  enterOfflineEnvironment(realpathSync(options.home));
  const host = await openHost(repoRoot, artifacts);
  const summary = emptySummary(artifacts.versions);

  return supervise(
    summary,
    { scenarios: planned, accounts: Object.values(USERS) },
    {
      fence: host.fence,
      runScenarios: () => runScenarios(host, planned, summary),
      quiesce: () => quiesceHost(host.uids, { urgent: interrupted }),
      interrupted: () => interrupted,
      writeSummary: (final) => {
        mkdirSync(dirname(options.summary), { recursive: true });
        writeFileSync(options.summary, `${JSON.stringify(final, null, 2)}\n`);
      },
      report,
    },
  );
}

const COMMANDS = ["prepare", "run", "all"];

function parseCommand(argv: string[]) {
  const { positionals, values } = parseArgs({
    args: argv,
    allowPositionals: true,
    options: {
      artifacts: { type: "string" },
      home: { type: "string" },
      summary: { type: "string" },
      scenario: { type: "string", multiple: true, default: [] },
    },
  });
  const [command = "", ...extra] = positionals;
  if (!COMMANDS.includes(command) || extra.length > 0)
    throw new PublicFailure("Expected prepare, run or all");

  const path = (name: "artifacts" | "home" | "summary") => {
    const value = values[name];
    if (!value) throw new PublicFailure(`Missing --${name}`);

    return resolve(value);
  };

  return { command, path, planned: planScenarios(values.scenario) };
}

async function main(argv: string[]): Promise<void> {
  const { command, path, planned } = parseCommand(argv);
  const artifacts = path("artifacts");
  for (const signal of ["SIGINT", "SIGTERM"] as const)
    process.on(signal, () => {
      interrupted = true;
      interruptCommands();
    });
  if (command !== "prepare") assertDisposableMacOSRunner(currentHost());
  if (command !== "run") {
    keepDiagnosticsIn(`${artifacts}.diagnostics.ndjson`);
    await prepareArtifacts({ repoRoot, artifacts, report });
  }
  if (command === "prepare") return;
  const problems = await runOffline(
    { artifacts, home: path("home"), summary: path("summary") },
    planned,
  );
  for (const problem of problems) report(problem);
  if (problems.length > 0) process.exitCode = 1;
}

if (import.meta.main)
  await main(process.argv.slice(2)).catch((error: unknown) => {
    report(publicMessage(error));
    process.exitCode = 2;
  });
