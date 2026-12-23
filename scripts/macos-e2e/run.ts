/**
 * Runs Foreman's release binaries on a disposable macOS host.
 *
 *   run.ts prepare --artifacts <dir> [selection]              builds fixtures; may use the network
 *   run.ts run --artifacts <dir> --home <dir> --summary <file> [selection]
 *   run.ts all --artifacts <dir> --home <dir> --summary <file> [selection]
 *
 * The selection is `--suite stock|loopback|all`, or `--scenario <id>` once for each scenario. The
 * default is the stock suite. The loopback suite replaces `foreman-brokerd` and `foremand` with
 * test-only hosts that talk to a fake GitHub on 127.0.0.1.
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
import { planScenarios, suiteOf, type ScenarioId } from "./lib/plan.ts";
import { openArtifacts } from "./lib/prepared.ts";
import { prepareArtifacts } from "./lib/prepare.ts";
import { assertPristineHost } from "./lib/pristine.ts";
import { interruptCommands } from "./lib/process.ts";
import { quiesceHost } from "./lib/quiesce.ts";
import {
  DELEGATED_SCENARIO,
  emptyNestedResult,
  emptySummary,
  recordScenario,
  type Check,
  type NestedResult,
  type RunSummary,
} from "./lib/summary.ts";
import { supervise } from "./lib/supervise.ts";
import { lifecycleAndArm } from "./scenarios/loopback-lifecycle-and-arm.ts";
import { racesConflictsAndCatchup } from "./scenarios/loopback-races-conflicts-and-catchup.ts";
import { visualQaAndDelegated } from "./scenarios/loopback-visual-qa-and-delegated.ts";
import { onStage } from "./scenarios/loopback.ts";
import { negativeSecurityIsolation } from "./scenarios/negative-security-isolation.ts";
import { processLifecycle } from "./scenarios/process-lifecycle.ts";
import { provisionAndUpgrade } from "./scenarios/provision-and-upgrade.ts";

type Scenario = (
  host: Host,
  check: Check,
  nested: NestedResult,
) => Promise<void>;

const SCENARIOS: Readonly<Record<ScenarioId, Scenario>> = {
  "stock-provision-and-upgrade": provisionAndUpgrade,
  "stock-negative-security-isolation": negativeSecurityIsolation,
  "stock-apfs-git-process-lifecycle": processLifecycle,
  "loopback-lifecycle-and-arm": onStage(lifecycleAndArm),
  "loopback-races-conflicts-and-catchup": onStage(racesConflictsAndCatchup),
  [DELEGATED_SCENARIO]: onStage(visualQaAndDelegated),
};

const repoRoot = resolve(import.meta.dirname, "../..");
let interrupted = false;

const report = (message: string) => {
  console.error(`macos-e2e: ${message}`);
};

async function runScenarios(
  host: Host,
  planned: readonly ScenarioId[],
  summary: RunSummary,
): Promise<void> {
  for (const id of planned) {
    report(`running ${id}`);
    const nested = emptyNestedResult();
    if (id === DELEGATED_SCENARIO) summary.delegated_acceptance = nested;
    const result = await recordScenario(
      id,
      async (check) => {
        await SCENARIOS[id](host, check, nested);
        await host.fence.assertQuiet(`during ${id}`);
        check("offline: PF blocked no unexpected packet", true);
      },
      report,
    );
    summary.scenarios.push(result);
    if (result.status === "failed") return;
  }
}

async function quiesce(host: Host): Promise<void> {
  try {
    await quiesceHost(host.uids, { urgent: interrupted });
  } finally {
    await host.closeLoopback?.();
  }
}

async function runOffline(
  options: { artifacts: string; home: string; summary: string },
  planned: readonly ScenarioId[],
): Promise<string[]> {
  await assertPristineHost();
  const artifacts = openArtifacts(options.artifacts);
  mkdirSync(options.home, { mode: 0o700 });
  keepDiagnosticsIn(join(options.home, "diagnostics.ndjson"));
  enterOfflineEnvironment(realpathSync(options.home));
  const host = await openHost(repoRoot, artifacts);
  const summary = emptySummary(artifacts.versions, suiteOf(planned));

  return supervise(
    summary,
    { scenarios: planned, accounts: Object.values(USERS) },
    {
      fence: host.fence,
      runScenarios: () => runScenarios(host, planned, summary),
      quiesce: () => quiesce(host),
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
      suite: { type: "string" },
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

  return {
    command,
    path,
    planned: planScenarios(values.scenario, values.suite),
  };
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
    await prepareArtifacts({
      repoRoot,
      artifacts,
      loopback: suiteOf(planned) !== "stock",
      report,
    });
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
