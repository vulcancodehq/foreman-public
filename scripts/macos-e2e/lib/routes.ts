import { isDeepStrictEqual } from "node:util";
import type { Fields } from "../../packaging/json-fields.ts";
import { ROLES_FILE } from "./layout.ts";

export interface ImplementerEntry {
  harness: string;
  model: string;
  effort: string;
}

export type Route = "default" | "claude" | "codex";

/** Without a repository, the CLI refuses to choose between several harnesses for the default. */
function expectedRoute(
  route: Route,
  entries: readonly ImplementerEntry[],
): { entry: ImplementerEntry } | { error: string } {
  if (route === "default") {
    const [entry, ...others] = entries;

    return entry && others.length === 0
      ? { entry }
      : { error: "has multiple implementer harnesses" };
  }
  const entry = entries.find(({ harness }) => harness === route);

  return entry ? { entry } : { error: `does not set implementer for ${route}` };
}

export function explainsRoute(
  rows: readonly Fields[],
  route: Route,
  entries: readonly ImplementerEntry[],
): boolean {
  const expected = expectedRoute(route, entries);
  const selected = ["route", "model", "effort"].map((name) =>
    rows.filter(({ key }) => key === `implementer.${name}`),
  );
  if (!selected.every((found) => found.length === 1)) return false;
  const explained = selected.flat();
  const values =
    "entry" in expected
      ? [expected.entry.harness, expected.entry.model, expected.entry.effort]
      : [null, null, null];
  const error =
    "entry" in expected
      ? undefined
      : `roles file ${ROLES_FILE} ${expected.error}`;

  return (
    isDeepStrictEqual(
      explained.map(({ value }) => value),
      values,
    ) &&
    explained.every(
      (row) =>
        row.source === ROLES_FILE &&
        (error === undefined
          ? row.error === undefined
          : typeof row.error === "string" && row.error.startsWith(error)),
    )
  );
}
