import type { Fields } from "../../packaging/json-fields.ts";
import type { Cases } from "../drivers/isolation-probes.ts";
import type { Check } from "./summary.ts";

/** Checks a report that a lane account wrote. Only names from `cases` become assertion IDs. */
export function checkProbes(
  check: Check,
  phase: string,
  { reported, cases }: { reported: Fields; cases: Cases },
): void {
  const expected = Object.keys(cases).sort();
  check(
    `${phase}: the report holds exactly the expected cases`,
    Object.keys(reported).sort().join("\n") === expected.join("\n"),
    reported,
  );
  for (const [name, accepted] of Object.entries(cases)) {
    const code = reported[name];
    check(
      `${phase}: ${name}`,
      typeof code === "string" && accepted.includes(code),
      code,
    );
  }
}
