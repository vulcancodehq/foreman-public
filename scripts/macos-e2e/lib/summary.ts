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

/** Assertions that a scenario reports a second time, apart from the rest of its own. */
export interface NestedResult {
  ok: boolean;
  assertion_count: number;
  failed_count: number;
}

export const RUN_FAILURES = [
  "scenario-run",
  "interrupted",
  "quiesce",
  "final-egress-check",
  "teardown",
] as const;

export type RunFailure = (typeof RUN_FAILURES)[number];

/** Scenario that reports its delegated-acceptance assertions apart from the others. */
export const DELEGATED_SCENARIO = "loopback-visual-qa-and-delegated";

export const SUITE_NAMES = ["stock", "loopback", "all"] as const;

export type SuiteName = (typeof SUITE_NAMES)[number];

export interface RunSummary {
  format: 1;
  suite: `macos-e2e-${SuiteName}`;
  versions: { previous: string; current: string };
  scenarios: ScenarioResult[];
  /** Present only when the plan includes the scenario that delegates an acceptance. */
  delegated_acceptance?: NestedResult;
  skipped: string[];
  offline: {
    /** Whether PF still had every rule, and no new packet, after all services stopped. */
    verified: boolean;
    verified_accounts: string[];
    unexpected_blocked_packets: number;
  };
  failures: RunFailure[];
}

export const emptySummary = (
  versions: RunSummary["versions"],
  suite: SuiteName = "stock",
): RunSummary => ({
  format: 1,
  suite: `macos-e2e-${suite}`,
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

export const emptyNestedResult = (): NestedResult => ({
  ok: false,
  assertion_count: 0,
  failed_count: 0,
});

/** Runs `work` and counts its assertions in `result`, which stays failed until all of them hold. */
export async function countAssertions(
  result: NestedResult,
  check: Check,
  work: (check: Check) => Promise<void>,
): Promise<void> {
  await work((id, ok, detail) => {
    result.assertion_count += 1;
    if (!ok) result.failed_count += 1;
    check(id, ok, detail);
  });
  result.ok = result.assertion_count > 0 && result.failed_count === 0;
}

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

/** Refuses a missing, empty or failed result, and one that no planned scenario explains. */
function delegatedProblems(
  result: NestedResult | undefined,
  isPlanned: boolean,
): string[] {
  if (!isPlanned)
    return result === undefined
      ? []
      : ["delegated acceptance ran without its scenario"];

  return result?.ok === true &&
    result.assertion_count > 0 &&
    result.failed_count === 0
    ? []
    : ["delegated acceptance did not pass"];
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
    ...delegatedProblems(
      summary.delegated_acceptance,
      scenarios.includes(DELEGATED_SCENARIO),
    ),
    ...offlineProblems(summary.offline, accounts),
    ...summary.failures.map((failure) => `${failure} failed`),
  ];
}
