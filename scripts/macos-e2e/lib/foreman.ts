import { lstatSync } from "node:fs";
import type { Fields } from "../../packaging/json-fields.ts";
import { sha256 } from "../../packaging/reviewed-notices.ts";
import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { PEM_PARTS } from "../drivers/implement-lane.ts";
import { unixRpc } from "../drivers/unix-rpc.ts";
import { ROLES } from "./configure.ts";
import {
  CommandFailure,
  wireCode,
  type PressureCode,
  type PublicCode,
} from "./failure.ts";
import { FIXTURE_REPO } from "./fixture.ts";
import { FOREMAN } from "./layout.ts";
import { PROVIDER_ROUTE } from "./routes.ts";
import {
  orInterrupted,
  run,
  until,
  type Clock,
  type CommandOptions,
  type CommandResult,
  type Executor,
} from "./process.ts";
import {
  hostGuard,
  nullUnlessViolation,
  type SchemaGuard,
} from "./schema-guard.ts";
import { fenced } from "./seatbelt.ts";

export const founderRpc = (path: string, op: string, params: unknown) =>
  orInterrupted(unixRpc(path, op, params));

const REMOTE_RE =
  /^remote RPC error \((?<remote>[a-z_]+)(?:, retry_at=-?\d+)?\): (?<reason>.*)$/s;
const PRESSURE_REASONS: ReadonlyMap<string, PressureCode> = new Map([
  ["host pressure is warn: pausing new lane launches", "pressure_warn"],
  ["host pressure is warn: holding lane resumes", "pressure_warn"],
  ["host pressure is critical: pausing new lane launches", "pressure_critical"],
  ["host pressure is critical: holding lane resumes", "pressure_critical"],
]);

/**
 * Reads the reason from the JSON error of a failed `foreman` command. Most commands, `launch`
 * among them, print the code of `foremand` only inside the `error` text. Two codes that disagree
 * are no reason.
 */
export function foremanCode(stdout: string): PublicCode | undefined {
  const { code, error } = parseLine(stdout);
  const message = typeof error === "string" ? error : "";
  const { remote = code, reason = message } =
    REMOTE_RE.exec(message)?.groups ?? {};
  if (code !== undefined && code !== remote) return undefined;
  const known = wireCode(remote);

  return known === "concurrency_limit"
    ? (PRESSURE_REASONS.get(reason) ?? known)
    : known;
}

/** Outlasts the decay of the one-minute CPU load, which `foremand` counts as host pressure. */
export const PRESSURE_WAIT = { timeoutMs: 180_000, intervalMs: 5_000 };

const isPressure = (error: unknown) =>
  error instanceof CommandFailure &&
  (error.code === "pressure_warn" || error.code === "pressure_critical");

/** Repeats a launch or resume that `foremand` refuses for host pressure, before it reserves a lane. */
export const outlastPressure = (
  subject: string,
  start: () => Promise<Fields>,
  { clock }: { clock?: Clock } = {},
): Promise<Fields> =>
  until(
    `host pressure to let ${subject} start`,
    () =>
      start().catch((error: unknown) => {
        if (isPressure(error)) return false;
        throw error;
      }),
    { ...PRESSURE_WAIT, clock },
  );

/** Output of a replaced executor is synthetic, so by default only the installed CLI is judged. */
const guardFor = (options?: CommandOptions): SchemaGuard | undefined =>
  options?.execute === undefined ? hostGuard : undefined;

/** Parses the output of a command, and judges it if the command succeeded. */
const parseOutput = (
  args: readonly string[],
  { code, stdout }: CommandResult,
  guard?: SchemaGuard,
): Fields =>
  code === 0 && guard
    ? guard.parse(args, stdout)
    : jsonRecord(JSON.parse(stdout));

/** Calls the installed CLI inside the founder's network fence and parses its JSON output. */
export async function foremanJson(
  args: readonly string[],
  options?: CommandOptions,
  guard = guardFor(options),
): Promise<Fields> {
  const result = await fenced([FOREMAN, ...args, "--json"], {
    timeoutMs: 75_000,
    codeOf: foremanCode,
    ...options,
  });

  return parseOutput(args, result, guard);
}

/** Runs a CLI command that needs `sudo`, which Seatbelt would refuse. */
export async function privilegedForeman(
  args: readonly string[],
  options?: CommandOptions,
  guard = guardFor(options),
): Promise<{ code: number; output: Fields }> {
  const result = await run(FOREMAN, [...args, "--json"], {
    cwd: "/",
    timeoutMs: 300_000,
    allowFailure: true,
    ...options,
  });

  return { code: result.code, output: parseOutput(args, result, guard) };
}

export const status = (options?: CommandOptions, guard?: SchemaGuard) =>
  foremanJson(["status"], options, guard);

export function waitForForemand(
  syncConfigured: boolean,
  { execute, clock }: { execute?: Executor; clock?: Clock } = {},
  guard?: SchemaGuard,
): Promise<Fields> {
  return until(
    "foremand to serve its control socket",
    async (timeoutMs) => {
      const current = await status({ execute, timeoutMs }, guard).catch(
        nullUnlessViolation,
      );

      return current?.github_sync_configured === syncConfigured && current;
    },
    { clock },
  );
}

const CAPABILITY_RE = /v1\.[\w-]{20,}\.[\w-]{32,}/;
const TOKEN_RE = /\bgh[oprsu]_|\bgithub_pat_|\bsk-or-/;

/** Finds no known secret, no part of the synthetic key, and nothing like a capability or token. */
export const isScrubbed = (content: string, secrets: readonly string[]) =>
  !CAPABILITY_RE.test(content) &&
  !TOKEN_RE.test(content) &&
  !PEM_PARTS.some((part) => content.includes(part)) &&
  secrets.every((secret) => !content.includes(secret));

/**
 * Whether the key that a lane printed over several records was withheld from both streams, and the
 * oversized result after it was shortened instead of withheld with the key.
 */
export function holdsWithheldPem(records: readonly Fields[]): boolean {
  const withheld = (stream: string) =>
    records.some(
      ({ event, reason, source }) =>
        event === "text_withheld" &&
        reason === "pem_block" &&
        source === stream,
    );

  const printed = (from: string, pattern: RegExp) =>
    records.some(
      ({ stream, text: line }) =>
        stream === from && typeof line === "string" && pattern.test(line),
    );

  return (
    withheld("stdout") &&
    withheld("stderr") &&
    printed("stderr", /^\[REDACTED_PEM_BLOCK\]$/) &&
    printed("stdout", /… \[\d+ bytes omitted\]/)
  );
}

/** Whether a file is 0600, or a directory 0700, and belongs to this account. */
export function isPrivate(path: string): boolean {
  const entry = lstatSync(path);
  const mode = entry.mode & 0o7777;

  return (
    entry.uid === process.getuid?.() &&
    (entry.isDirectory()
      ? mode === 0o700
      : entry.isFile() && entry.nlink === 1 && mode === 0o600)
  );
}

/** Whether each named rule holds. The names become assertion IDs. */
export type Rules = Readonly<Record<string, boolean>>;

const isRow = (value: unknown): value is Fields =>
  isRecord(value) && Object.keys(value).length > 0;

/** Screens are the only `.json` files with one value per line instead of one array. */
const isArrayFile = (path: string) =>
  path.endsWith(".json") && !path.startsWith("qa/screens/");

/** Counts the records of a bundle file. A file that breaks the layout of its kind has none. */
export function countRecords(path: string, content: string): number {
  if (!content.endsWith("\n")) return 0;
  try {
    const parsed: unknown = isArrayFile(path)
      ? JSON.parse(content)
      : content
          .slice(0, -1)
          .split("\n")
          .map((line): unknown => JSON.parse(line));

    return Array.isArray(parsed) && parsed.every(isRow) ? parsed.length : 0;
  } catch {
    return 0;
  }
}

type Field = (value: unknown) => boolean;
type Shape = Readonly<Record<string, Field>>;

const count: Field = (value) =>
  Number.isSafeInteger(value) && Number(value) >= 0;

const optional =
  (field: Field): Field =>
  (value) =>
    value === null || field(value);

const matches =
  (pattern: RegExp): Field =>
  (value) =>
    typeof value === "string" && pattern.test(value);

const memberOf = (values: readonly unknown[]): Field => {
  const members = new Set(values);

  return (value) => members.has(value);
};

const oneOf = (words: string) => memberOf(words.split(" "));

const each = (names: string, field: Field): Shape =>
  Object.fromEntries(names.split(" ").map((name) => [name, field]));

const shaped =
  (shape: Shape): Field =>
  (value) =>
    isRecord(value) &&
    Object.keys(value).sort().join() === Object.keys(shape).sort().join() &&
    Object.entries(shape).every(([name, field]) => field(value[name]));

const all = (names: string, field: Field) => shaped(each(names, field));

const optionalCount = optional(count);
const flag = memberOf([true, false]);
const uuid = matches(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/);
const commit = matches(/^[0-9a-f]{40}$/);
const harness = oneOf("claude codex agy explicit unknown");
const errorCode = oneOf(
  "backend_error broker_error cancelled capture_failed concurrency_limit conflict daemon_restarted evidence_error forbidden git_error github_error image_error incomplete_review internal_error invalid_input invalid_json invalid_params io_error not_found payload_too_large qa_error rate_limited scope_mismatch shutting_down stale_pr store_error timeout vision_failed workspace_error other",
);

/** Rust numbers a secondary reviewer by 60 bits of a digest, plus one. */
const MAX_SECONDARY = 2n ** 60n;

const reviewerId: Field = (value) => {
  if (value === "primary") return true;
  if (typeof value !== "string") return false;
  const [, digits] = /^secondary-([1-9]\d*)$/.exec(value) ?? [];

  return digits !== undefined && BigInt(digits) <= MAX_SECONDARY;
};

const EVERY_KIND: Shape = {
  schema_version: count,
  kind: oneOf(
    "lane_generation review_job qa_assessment refine_attempt closure_review closure_followup",
  ),
  repo: matches(/^repo-[0-9a-f]{12}$/),
};

const CATALOGUED = Object.values(ROLES.roles).map(({ model }) => model);

const SHARED: Shape = {
  ...EVERY_KIND,
  ...each("ended_at_ms duration_ms bytes_dropped", optionalCount),
  /** The export replaces the name of any model that is not in Foreman's catalogue by `custom`. */
  model: optional(memberOf(["custom", ...CATALOGUED])),
  effort: optional(oneOf("low medium high xhigh max ultra")),
  capture_status: oneOf(
    "active complete truncated partial interrupted write_failed pruned unavailable",
  ),
};

/** Fields that only the records of `foreman-reviewerd` and `foreman-qad` share. */
const SIDECAR: Shape = {
  ...each("corr_issue transcript_bytes", optionalCount),
  head_sha: optional(commit),
  corr_attempt_id: optional(uuid),
  corr_source: optional(oneOf("cap_claims founder_hint")),
  harness: optional(harness),
  error_code: optional(errorCode),
};

/** The records of `crates/foreman-protocol/src/telemetry.rs`, by kind. */
const RECORDS: Readonly<Record<string, Field>> = {
  lane_generation: shaped({
    ...SHARED,
    ...each("issue attempt_num generation started_at_ms", count),
    ...each(
      "pr rounds_reported followups_count bytes_captured peak_input_tokens context_window_tokens auto_compact_tokens compaction_count uncached_input_tokens cached_input_tokens cache_creation_input_tokens output_tokens",
      optionalCount,
    ),
    attempt_id: uuid,
    role: optional(oneOf("implementer designer")),
    skill: optional(oneOf("pair:implement pair:design custom")),
    route: oneOf("primary routed fallback"),
    account: oneOf("primary routed"),
    provider: optional(memberOf(["openrouter", PROVIDER_ROUTE.provider])),
    harness,
    current_lane_state: oneOf(
      "starting running parked_armed resuming exited merged retired",
    ),
    outcome: optional(
      oneOf(
        "completed exited_with_pr hand_back ask_user not_actionable failed killed stopped signaled",
      ),
    ),
    exit_code: optional(
      oneOf(
        "zero nonzero signaled not_logged_in exited_during_restart unknown",
      ),
    ),
    park_disposition: optional(oneOf("auto_parked manual_parked")),
    phases_ms: all("provision_ms spawn_ms first_observed_pr_ms", optionalCount),
  }),
  review_job: shaped({
    ...SHARED,
    ...SIDECAR,
    ...each("pr round discussion_exchanges", count),
    ...each("origin_issue admitted_at_ms started_at_ms", optionalCount),
    ...each("origin_attempt_id loop_id", optional(uuid)),
    job_id: uuid,
    reviewer_id: reviewerId,
    job_kind: oneOf("review discuss other"),
    scope: oneOf("full follow_up new_loop rebase ci_fix discuss other"),
    state: oneOf("queued running completed failed stale cancelled other"),
    verdict: optional(oneOf("approve request_changes comment other")),
    phases_ms: optional(
      all(
        "context_ms workspace_ms backend_ms verify_ms publish_ms",
        optionalCount,
      ),
    ),
    findings_by_severity: optional(all("low medium high blocker", count)),
    resolutions_by_disposition: optional(
      all("fix discuss withdrawn maintained resolved", count),
    ),
    verifier_decisions: optional(all("kept rejected duplicate", count)),
  }),
  qa_assessment: shaped({
    ...SHARED,
    ...SIDECAR,
    ...each("screens_total screens_passed screens_failed", count),
    ...each("vision_invoked started_at_ms", count),
    pr: optionalCount,
    assessment_id: uuid,
    target_kind: oneOf("pr_screens default_branch"),
    status: oneOf(
      "running completed partial skipped already_assessed failed cancelled interrupted",
    ),
    phases_ms: optional(
      all("capture_ms baseline_ms vision_ms publish_ms", optionalCount),
    ),
  }),
  refine_attempt: shaped({
    ...EVERY_KIND,
    ...each("issue started_at_ms ended_at_ms duration_ms", count),
    ...each("gap_count warning_count", count),
    attempt_id: uuid,
    dry_run: flag,
    outcome: oneOf(
      "applied dry_run_ok partial refused_gaps refused_conflict refused_ineligible verifier_rejected error",
    ),
    failure_code: optional(
      oneOf(
        "draft_malformed draft_gaps draft_findings draft_stale draft_unverified revision_unverified revision_stale base_unavailable issue_ineligible label_write_failed body_write_unconfirmed invalid_params invalid_config not_found conflict github_error git_error store_error internal_error",
      ),
    ),
    phases_ms: shaped({ preview_ms: count, apply_ms: optionalCount }),
  }),
  closure_review: shaped({
    ...EVERY_KIND,
    ...each("source_issue reviewed_leaves product_gaps", count),
    ...each("production_items created_at_ms", count),
    review_id: uuid,
    source_kind: oneOf("epic goal"),
    has_rfc: flag,
  }),
  closure_followup: shaped({
    ...EVERY_KIND,
    ...each("source_issue followup_issue wave created_at_ms", count),
    resolution: oneOf("created reused"),
    gap_kind: oneOf(
      "intent_gap sibling_parity deferred_scope impl_escape policy_gate prod_verify hygiene",
    ),
    leaked_stage: oneOf(
      "investigation refiner verifier implementer pair_reviewer tooling post_deploy",
    ),
  }),
};

/** The kinds that every run of the suite produces. It refines and closes no issue. */
const EXPECTED_KINDS = ["lane_generation", "review_job", "qa_assessment"];

const isDocumented = (record: Fields) =>
  RECORDS[String(record.kind)]?.(record) === true;

/** Returns an empty record for a line that is not a JSON object, which then breaks each rule. */
export function parseLine(line: string): Fields {
  try {
    return jsonRecord(JSON.parse(line));
  } catch {
    return {};
  }
}

const orderOf = ({ kind, ...times }: Fields) =>
  Number(
    kind === "review_job"
      ? times.admitted_at_ms
      : (times.started_at_ms ?? times.created_at_ms ?? Number.NaN),
  );

const PSEUDONYM = `repo-${sha256(FIXTURE_REPO).slice(0, 12)}`;

/** Judges a whole `foreman telemetry export --scrub-repo-names` file. */
export function telemetryRules(
  content: string,
  secrets: readonly string[],
): Rules {
  const records = content.replace(/\n$/, "").split("\n").map(parseLine);
  const kinds = new Set(records.map(({ kind }) => kind));
  const times = records.map(orderOf);

  return {
    "every record has schema version 1": records.every(
      ({ schema_version }) => schema_version === 1,
    ),
    "lanes, reviews and assessments are all present": EXPECTED_KINDS.every(
      (kind) => kinds.has(kind),
    ),
    "each repository appears only as its pseudonym":
      records.every(({ repo }) => repo === PSEUDONYM) &&
      FIXTURE_REPO.split("/").every((name) => !content.includes(name)),
    "every record holds exactly its documented metadata":
      records.every(isDocumented),
    "every routed lane names its model only as custom": records.every(
      ({ kind, account, model }) =>
        kind !== "lane_generation" ||
        account !== "routed" ||
        model === "custom",
    ),
    "the records are ordered newest first": times.every(
      (time, index) => time > 0 && time <= (times[index - 1] ?? Infinity),
    ),
    "no capability or token is present": isScrubbed(content, secrets),
  };
}
