/**
 * Accepts the summaries of a macOS E2E run only when its shards passed every scenario exactly once.
 *
 *   verify-summary.ts --shards <n> --dir <dir>
 *
 * `<dir>` holds one `macos-e2e-summary-shard-<i>/foreman-e2e-summary.json` for each shard and
 * nothing else. Exits with 0 when the run passed, 1 on findings and 2 on a usage error or a file
 * that cannot be read or parsed. The files are untrusted, so no message repeats their text unless
 * it is a printable assertion ID.
 */
import { lstatSync, readFileSync, readdirSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { jsonRecord } from "../distribution/json.ts";
import {
  list,
  matching,
  nonNegativeInteger,
  oneOf,
  rows,
  strict,
  type Fields,
} from "../packaging/json-fields.ts";
import { USERS } from "./lib/accounts.ts";
import { PublicFailure } from "./lib/failure.ts";
import { planScenarios } from "./lib/plan.ts";
import {
  RUN_FAILURES,
  SUITE_NAMES,
  runProblems,
  type RunSummary,
} from "./lib/summary.ts";
import { SEMVER_RE, compareVersions } from "./lib/versions.ts";

const SUMMARY_FILE = "foreman-e2e-summary.json";
const MAX_SHARDS = 99;
const ASSERTION_ID_RE = /^[\x20-\x7e]{1,200}$/;
const ACCOUNTS = Object.values(USERS);
const PLANNED = planScenarios([], "all");
const SUITES = SUITE_NAMES.map(
  (name): RunSummary["suite"] => `macos-e2e-${name}`,
);

const flag = (record: Fields, key: string) => oneOf(record, key, [true, false]);

const choices = <const T>(
  record: Fields,
  key: string,
  values: readonly T[],
): T[] =>
  list(record, key).map((value) => oneOf({ [key]: value }, key, values));

function parseVersions(value: unknown): RunSummary["versions"] {
  const record = jsonRecord(value);
  const previous = matching(record, "previous", SEMVER_RE);
  const current = matching(record, "current", SEMVER_RE);
  if (!(compareVersions(previous, current) < 0))
    throw new PublicFailure("The versions are not in upgrade order");

  return { previous, current };
}

const parseScenario = (record: Fields): RunSummary["scenarios"][number] => ({
  id: oneOf(record, "id", PLANNED),
  status: oneOf(record, "status", ["passed", "failed"]),
  duration_ms: nonNegativeInteger(record, "duration_ms"),
  assertions: rows(record, "assertions").map((assertion) => ({
    id: matching(assertion, "id", ASSERTION_ID_RE),
    ok: flag(assertion, "ok"),
  })),
});

function parseDelegated(value: unknown): RunSummary["delegated_acceptance"] {
  const record = jsonRecord(value);

  return {
    ok: flag(record, "ok"),
    assertion_count: nonNegativeInteger(record, "assertion_count"),
    failed_count: nonNegativeInteger(record, "failed_count"),
  };
}

function parseOffline(value: unknown): RunSummary["offline"] {
  const record = jsonRecord(value);

  return {
    verified: flag(record, "verified"),
    verified_accounts: choices(record, "verified_accounts", ACCOUNTS),
    unexpected_blocked_packets: nonNegativeInteger(
      record,
      "unexpected_blocked_packets",
    ),
  };
}

const parseSummary = strict((record): RunSummary => ({
  format: oneOf(record, "format", [1]),
  suite: oneOf(record, "suite", SUITES),
  versions: parseVersions(record.versions),
  scenarios: rows(record, "scenarios").map(parseScenario),
  skipped: choices(record, "skipped", PLANNED),
  offline: parseOffline(record.offline),
  failures: choices(record, "failures", RUN_FAILURES),
  ...("delegated_acceptance" in record && {
    delegated_acceptance: parseDelegated(record.delegated_acceptance),
  }),
}));

function entryProblems(
  directory: string,
  kind: "file" | "directory",
  names: readonly string[],
): string[] {
  const entries = readdirSync(directory, { withFileTypes: true });
  const found = new Set(
    entries
      .filter((entry) =>
        kind === "file" ? entry.isFile() : entry.isDirectory(),
      )
      .map(({ name }) => name),
  );
  const extra = entries.filter(({ name }) => !names.includes(name)).length;

  return [
    ...names
      .filter((name) => !found.has(name))
      .map((name) => `${name} is missing or is not a real ${kind}`),
    ...(extra === 0 ? [] : [`unexpected entries: ${String(extra)}`]),
  ];
}

function readJson(path: string): unknown {
  const text = readFileSync(path, "utf8");
  try {
    return JSON.parse(text);
  } catch {
    throw new PublicFailure("A summary is not valid JSON");
  }
}

type Shard =
  { ok: true; summary: RunSummary } | { ok: false; problems: string[] };

function readShard(directory: string): Shard {
  const problems = entryProblems(directory, "file", [SUMMARY_FILE]);
  if (problems.length > 0) return { ok: false, problems };
  const value = readJson(join(directory, SUMMARY_FILE));
  try {
    return { ok: true, summary: parseSummary(value) };
  } catch (error) {
    const reason = error instanceof Error ? error.message : "Invalid summary";

    return { ok: false, problems: [reason] };
  }
}

function shardProblems(shard: Shard): string[] {
  if (!shard.ok) return shard.problems;
  const ran = new Set(shard.summary.scenarios.map(({ id }) => id));

  return runProblems(shard.summary, {
    scenarios: PLANNED.filter((id) => ran.has(id)),
    accounts: ACCOUNTS,
  });
}

function partitionProblems(summaries: readonly RunSummary[]): string[] {
  const ran = summaries.flatMap(({ scenarios }) =>
    scenarios.map(({ id }) => id),
  );

  return PLANNED.flatMap((id) => {
    const times = ran.filter((other) => other === id).length;

    return times === 1 ? [] : [`${id} ran ${String(times)} times`];
  });
}

export type Verdict =
  | { ok: true; scenarios: number; assertions: number; durationMs: number }
  | { ok: false; problems: string[] };

export function verifySummaries(root: string, shardCount: number): Verdict {
  if (
    !Number.isSafeInteger(shardCount) ||
    shardCount < 1 ||
    shardCount > MAX_SHARDS
  )
    throw new PublicFailure("The shard count must be an integer from 1 to 99");
  const directory = resolve(root);
  if (!lstatSync(directory).isDirectory())
    throw new PublicFailure("--dir must be a real directory");
  const names = Array.from(
    { length: shardCount },
    (_, index) => `macos-e2e-summary-shard-${String(index + 1)}`,
  );
  const layout = entryProblems(directory, "directory", names);
  if (layout.length > 0) return { ok: false, problems: layout };

  const shards = names.map((name) => readShard(join(directory, name)));
  const summaries = shards.flatMap((shard) =>
    shard.ok ? [shard.summary] : [],
  );
  const problems = [
    ...shards.flatMap((shard, index) =>
      shardProblems(shard).map(
        (problem) => `shard ${String(index + 1)}: ${problem}`,
      ),
    ),
    ...(summaries.length === shardCount ? partitionProblems(summaries) : []),
  ];
  if (problems.length > 0) return { ok: false, problems };
  const scenarios = summaries.flatMap((summary) => summary.scenarios);

  return {
    ok: true,
    scenarios: scenarios.length,
    assertions: scenarios.flatMap(({ assertions }) => assertions).length,
    durationMs: scenarios.reduce(
      (sum, { duration_ms }) => sum + duration_ms,
      0,
    ),
  };
}

function parseOptions(args: string[]): { shards: number; dir: string } {
  const { values } = parseArgs({
    args,
    options: { shards: { type: "string" }, dir: { type: "string" } },
  });
  const { shards = "", dir } = values;
  if (!/^[1-9]\d?$/.test(shards) || !dir)
    throw new PublicFailure("Expected --shards <1-99> --dir <dir>");

  return { shards: Number(shards), dir };
}

function main(args: string[]): void {
  const { shards, dir } = parseOptions(args);
  const verdict = verifySummaries(dir, shards);
  if (!verdict.ok) {
    for (const problem of verdict.problems)
      console.error(`macos-e2e-summary: ${problem}`);
    process.exitCode = 1;

    return;
  }
  const { scenarios, assertions, durationMs } = verdict;
  console.log(
    `macos-e2e-summary: passed shards=${String(shards)} scenarios=${String(scenarios)} assertions=${String(assertions)} duration_ms=${String(durationMs)}`,
  );
}

if (import.meta.main) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(
      `macos-e2e-summary: ${error instanceof Error ? error.message : "unexpected failure"}`,
    );
    process.exitCode = 2;
  }
}
