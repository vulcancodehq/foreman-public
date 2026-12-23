import { PublicFailure } from "./failure.ts";
import { DELEGATED_SCENARIO, SUITE_NAMES, type SuiteName } from "./summary.ts";

/**
 * In run order. The upgrade scenario needs a host that no other scenario has provisioned, and the
 * loopback scenarios replace two services of the stock ones.
 */
const SUITES = {
  stock: [
    "stock-provision-and-upgrade",
    "stock-negative-security-isolation",
    "stock-apfs-git-process-lifecycle",
  ],
  loopback: [
    "loopback-lifecycle-and-arm",
    "loopback-races-conflicts-and-catchup",
    DELEGATED_SCENARIO,
  ],
} as const;

export type ScenarioId = (typeof SUITES)[keyof typeof SUITES][number];

function scenariosOf(suite: SuiteName): readonly ScenarioId[] {
  return suite === "all"
    ? [...SUITES.stock, ...SUITES.loopback]
    : SUITES[suite];
}

function parseSuite(value: string | undefined): SuiteName | undefined {
  if (value === undefined) return undefined;
  const suite = SUITE_NAMES.find((name) => name === value);
  if (!suite) throw new PublicFailure("An unknown suite is requested");

  return suite;
}

/** Scenario IDs may come from either suite, unless `--suite` names one as well. */
export function planScenarios(
  requested: readonly string[],
  suiteFlag?: string,
): ScenarioId[] {
  const available = scenariosOf(
    parseSuite(suiteFlag) ?? (requested.length === 0 ? "stock" : "all"),
  );
  if (requested.some((id) => !available.some((known) => known === id)))
    throw new PublicFailure("An unknown scenario is requested");
  if (new Set(requested).size !== requested.length)
    throw new PublicFailure("A scenario is requested more than once");

  return available.filter(
    (id) => requested.length === 0 || requested.includes(id),
  );
}

/** Names the suite that a plan needs, which also decides what `prepare` builds. */
export function suiteOf(planned: readonly string[]): SuiteName {
  const [stock, loopback] = [SUITES.stock, SUITES.loopback].map((suite) =>
    suite.some((id) => planned.includes(id)),
  );
  if (stock && loopback) return "all";

  return loopback ? "loopback" : "stock";
}
