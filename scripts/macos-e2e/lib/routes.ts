import { isDeepStrictEqual } from "node:util";
import { jsonRecord } from "../../distribution/json.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import type { CommandResult } from "./process.ts";
import { ROLES_FILE } from "./layout.ts";

export interface ImplementerEntry {
  harness: string;
  model: string;
  effort: string;
}

export type Route = "default" | "claude" | "codex";

/** A host route on a provider that only `providers.json` defines. */
export const PROVIDER_ROUTE = {
  route: "e2e-provider-route",
  provider: "e2e-provider",
  model: "synthetic/provider",
  effort: "medium",
} as const;
const PROVIDER_KEY = "E2E_PROVIDER_KEY";
const PROVIDER_VARIABLE = "ANTHROPIC_AUTH_TOKEN";
const PROVIDER_SECRET = "synthetic-provider";

/** What the routed account's credential file holds for `PROVIDER_ROUTE`. */
export const PROVIDER_CREDENTIAL = { [PROVIDER_KEY]: PROVIDER_SECRET };

export const PROVIDERS = {
  version: 1,
  providers: {
    [PROVIDER_ROUTE.provider]: {
      base_url: "https://provider.example.test/api",
      credential_key: PROVIDER_KEY,
    },
  },
};

/** Whether `foreman roles show` lists the provider's route. */
export const listsProviderRoute = ({ implementer_providers }: Fields) =>
  Object.hasOwn(jsonRecord(implementer_providers ?? {}), PROVIDER_ROUTE.route);

export const FAILOVER_ORDER = [
  { route: "claude", account: "primary" },
  { route: PROVIDER_ROUTE.route, account: "routed" },
];

/** The arguments with which `foremand` starts a program that needs the provider's key. */
export const laneExecArgs = (home: string) =>
  `lane-exec --home ${home} --required-credential ${PROVIDER_KEY}=${PROVIDER_VARIABLE} -- /usr/bin/printenv ${PROVIDER_VARIABLE}`.split(
    " ",
  );

interface CredentialCase {
  name: string;
  file: string;
  mode?: string;
  /** Part of the refusal. Without one, the program must start with the key. */
  refusal?: string;
}

const pair = (key: string, value = PROVIDER_SECRET) => `"${key}":"${value}"`;

const own = pair(PROVIDER_KEY);
const other = pair("OPENROUTER_API_KEY");
const primary = `${own},${pair("anthropic_api_key")}`;
const spaced = pair(PROVIDER_KEY, `${PROVIDER_SECRET} x`);

/** Credential files of the routed account, and what `lane-exec` makes of each. */
export const CREDENTIAL_CASES: readonly CredentialCase[] = [
  { name: "its own key", file: own },
  { name: "a missing key", file: other, refusal: "is required" },
  {
    name: "a primary key",
    file: primary,
    refusal: "must not set ANTHROPIC_API_KEY",
  },
  { name: "a repeated key", file: `${own},${own}`, refusal: "repeats a key" },
  { name: "a spaced key", file: spaced, refusal: "one non-empty token" },
  { name: "a shared file", file: own, mode: "0640", refusal: "unsafe mode" },
];

/** Whether `lane-exec` started the program with the key, or refused without showing any secret. */
export const judgesCredential = (
  { refusal }: CredentialCase,
  { code, stdout, stderr }: CommandResult,
): boolean =>
  refusal === undefined
    ? code === 0 && stdout.trim() === PROVIDER_SECRET
    : code !== 0 &&
      stderr.includes(refusal) &&
      !`${stdout}${stderr}`.includes(PROVIDER_SECRET);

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
