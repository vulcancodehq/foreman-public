import { performance } from "node:perf_hooks";
import { PublicFailure, publicMessage, recordDiagnostic } from "./failure.ts";

interface Assertion {
  id: string;
  ok: boolean;
}

interface ScenarioResult {
  id: string;
  status: "passed" | "failed";
  duration_ms: number;
  assertions: Assertion[];
}

export type RunFailure =
  | "scenario-run"
  | "interrupted"
  | "quiesce"
  | "final-egress-check"
  | "teardown";

export interface RunSummary {
  format: 1;
  suite: "macos-e2e-stock";
  versions: { previous: string; current: string };
  scenarios: ScenarioResult[];
  skipped: string[];
  offline: {
    /** Whether PF still had every rule, and no new packet, after all services stopped. */
    verified: boolean;
    verified_accounts: string[];
    unexpected_blocked_packets: number;
  };
  failures: RunFailure[];
}

export const emptySummary = (versions: RunSummary["versions"]): RunSummary => ({
  format: 1,
  suite: "macos-e2e-stock",
  versions,
  scenarios: [],
  skipped: [],
  offline: {
    verified: false,
    verified_accounts: [],
    unexpected_blocked_packets: 0,
  },
  failures: [],
});

/**
 * Records an assertion, then throws when it does not hold. `id` is public, so it may contain only
 * names that this suite defines. `detail` reaches only the private diagnostics.
 */
export type Check = (id: string, ok: boolean, detail?: unknown) => void;

export async function recordScenario(
  id: string,
  scenario: (check: Check) => Promise<void>,
  report: (message: string) => void,
): Promise<ScenarioResult> {
  const assertions: Assertion[] = [];
  const started = performance.now();

  const check: Check = (name, ok, detail) => {
    assertions.push({ id: name, ok });
    if (ok) return;
    recordDiagnostic(name, detail);
    throw new PublicFailure(name);
  };

  let status: ScenarioResult["status"] = "passed";
  try {
    await scenario(check);
  } catch (error) {
    status = "failed";
    recordDiagnostic(id, error instanceof Error ? error.stack : error);
    report(`${id} failed: ${publicMessage(error)}`);
  }

  return {
    id,
    status,
    duration_ms: Math.round(performance.now() - started),
    assertions,
  };
}

function scenarioProblems(scenario: ScenarioResult): string[] {
  const names = scenario.assertions.map(({ id }) => id);

  return [
    ...(scenario.status === "passed" ? [] : [`${scenario.id} failed`]),
    ...(names.length > 0 ? [] : [`${scenario.id} asserted nothing`]),
    ...(new Set(names).size === names.length
      ? []
      : [`${scenario.id} repeats an assertion`]),
    ...scenario.assertions.flatMap((assertion) =>
      assertion.ok ? [] : [`${scenario.id}: ${assertion.id}`],
    ),
  ];
}

function offlineProblems(
  offline: RunSummary["offline"],
  accounts: readonly string[],
): string[] {
  const verified = [...offline.verified_accounts].sort().join("\n");

  return [
    ...(offline.verified ? [] : ["the final egress check did not pass"]),
    ...(accounts.length > 0 && verified === [...accounts].sort().join("\n")
      ? []
      : ["the negative control did not cover exactly the expected accounts"]),
    ...(offline.unexpected_blocked_packets === 0
      ? []
      : ["PF blocked unexpected packets"]),
  ];
}

export interface ExpectedRun {
  scenarios: readonly string[];
  accounts: readonly string[];
}

/** Accepts a run only when each planned scenario passed once, in order, without egress. */
export function runProblems(
  summary: RunSummary,
  { scenarios, accounts }: ExpectedRun,
): string[] {
  const ran = summary.scenarios.map(({ id }) => id);

  return [
    ...(scenarios.length > 0 ? [] : ["no scenario was planned"]),
    ...(ran.join("\n") === scenarios.join("\n")
      ? []
      : ["the run differs from its plan"]),
    ...summary.skipped.map((id) => `${id} was skipped`),
    ...summary.scenarios.flatMap(scenarioProblems),
    ...offlineProblems(summary.offline, accounts),
    ...summary.failures.map((failure) => `${failure} failed`),
  ];
}
