/** Checks the records that the founder reads without `sudo`: logs, debug bundles and telemetry. */
import {
  lstatSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  readlinkSync,
  rmSync,
  symlinkSync,
} from "node:fs";
import { dirname, join, relative } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { rows, text, type Fields } from "../../packaging/json-fields.ts";
import { LEAK_SENTINEL } from "../drivers/implement-lane.ts";
import { DENIED } from "../drivers/isolation-probes.ts";
import { USERS } from "../lib/accounts.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import {
  countRecords,
  holdsWithheldPem,
  isPrivate,
  isScrubbed,
  parseLine,
  telemetryRules,
  type Rules,
} from "../lib/foreman.ts";
import { LOG_DIR, TRANSCRIPTS, founderPaths } from "../lib/layout.ts";
import { checkProbes } from "../lib/probes.ts";
import { until } from "../lib/process.ts";
import type { Check } from "../lib/summary.ts";
import type { LaunchedLane } from "../loopback/lane-steps.ts";
import type { Pull } from "../loopback/model.ts";
import type { Stage } from "../loopback/stage.ts";

function checkRules(check: Check, phase: string, rules: Rules): void {
  for (const [rule, holds] of Object.entries(rules))
    check(`${phase}: ${rule}`, holds);
}

const REDACTED = "[REDACTED]";

/** Whether the tokens and the split key that a lane printed are present and were redacted. */
export const holdsRedactedLeak = (records: readonly Fields[]) =>
  records.some(
    ({ stream, text: line }) =>
      stream === "stdout" &&
      typeof line === "string" &&
      line.startsWith(LEAK_SENTINEL) &&
      line.includes(REDACTED),
  ) && holdsWithheldPem(records);

const holdsLeakLine = ({ records }: Fields) =>
  Array.isArray(records) && holdsRedactedLeak(records.filter(isRecord));

export interface BundleExpectation {
  pull: number;
  /** Files that must hold at least one record. */
  files: readonly string[];
  secrets: readonly string[];
}

const entriesOf = (directory: string) =>
  readdirSync(directory, { recursive: true, withFileTypes: true }).map(
    (entry) => ({ entry, path: join(entry.parentPath, entry.name) }),
  );

/** Judges the directory that `foreman debug-bundle` created. */
export function bundleRules(
  directory: string,
  { pull, files, secrets }: BundleExpectation,
): Rules {
  const entries = entriesOf(directory);
  const contents = new Map(
    entries
      .filter(({ entry }) => entry.isFile())
      .map(({ path }) => [
        relative(directory, path),
        readFileSync(path, "utf8"),
      ]),
  );
  const manifest = parseLine(contents.get("manifest.json") ?? "");
  const listed = Array.isArray(manifest.files)
    ? rows(manifest, "files").map(({ path }) => String(path))
    : [];

  return {
    "the directory is 0700 and each of its files 0600": [
      directory,
      ...entries.map(({ path }) => path),
    ].every(isPrivate),
    "the manifest declares a sensitive schema 1 bundle":
      manifest.schema_version === 1 &&
      manifest.sensitivity === "local_founder_only_contains_free_text",
    "the manifest names the pull request and every file":
      manifest.selector === `pr:${String(pull)}` &&
      manifest.repo === FIXTURE_REPO &&
      [...listed, "manifest.json"].sort().join() ===
        [...contents.keys()].sort().join(),
    "each expected file holds valid records": files.every(
      (path) => countRecords(path, contents.get(path) ?? "") > 0,
    ),
    "no capability or token is present": [...contents.values()].every(
      (content) => isScrubbed(content, secrets),
    ),
  };
}

/** Everything below a directory that a write could change. */
const snapshot = (directory: string) =>
  entriesOf(directory)
    .map(({ entry, path }) => {
      const { ino, mode, mtimeMs } = lstatSync(path);
      const target = entry.isSymbolicLink() ? readlinkSync(path) : null;
      const content = entry.isFile() ? readFileSync(path, "base64") : target;

      return { path, ino, mode, mtimeMs, content };
    })
    .sort((a, b) => a.path.localeCompare(b.path));

/**
 * Checks that a command refuses to write to a path that exists, or through a link, and that it
 * changes nothing in the directory of that path.
 */
export async function checkRefusals(
  stage: Pick<Stage, "exitCode">,
  check: Check,
  {
    phase,
    command,
    existing,
  }: { phase: string; command: readonly string[]; existing: string },
): Promise<void> {
  const [dangling, alias] = [`${existing}-dangling`, `${existing}-alias`];
  symlinkSync(`${existing}-absent`, dangling);
  symlinkSync(existing, alias);
  for (const [name, path] of [
    ["an existing path", existing],
    ["a link to nothing", dangling],
    ["a link to an existing path", alias],
  ] as const) {
    const before = snapshot(dirname(existing));
    const code = await stage.exitCode([...command, "--out", path]);
    check(`${phase}: ${name} is refused with status 2`, code === 2, code);
    check(
      `${phase}: the refusal of ${name} changes no file`,
      isDeepStrictEqual(snapshot(dirname(existing)), before),
    );
  }
}

async function withScratch(
  work: (directory: string) => Promise<void>,
): Promise<void> {
  const directory = mkdtempSync(join(founderPaths().home, "observability-"));
  try {
    await work(directory);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

const onPull = ({ number }: Pick<Pull, "number">) => [
  `pr:${String(number)}`,
  "--repo",
  FIXTURE_REPO,
];

/** Polls a log, because output and pull requests reach the daemons after the event they follow. */
const settledLog = (
  stage: Stage,
  args: readonly string[],
  isComplete: (log: Fields) => boolean,
): Promise<Fields> =>
  until(`foreman logs ${args[0] ?? ""} to be complete`, async (timeoutMs) => {
    const options = { allowFailure: true, timeoutMs };
    const log = await stage
      .foreman(["logs", ...args], options)
      .catch(() => null);

    return log !== null && isComplete(log) && log;
  });

const hasRecords = (log: Fields) =>
  Array.isArray(log.records) && log.records.length > 0;

/** Checks that neither lane account can open a file that is known to exist. */
async function checkUnreadable(
  stage: Stage,
  check: Check,
  [phase, path]: readonly [string, string],
): Promise<void> {
  for (const account of ["primary", "routed"] as const)
    checkProbes(check, `${phase}: ${USERS[account]}`, {
      reported: await stage.probe(account, ["files", JSON.stringify({ path })]),
      cases: { path: DENIED },
    });
}

interface LaneRecords {
  lane: LaunchedLane;
  pull: Pull;
  secrets: readonly string[];
}

async function checkLaneLog(
  stage: Stage,
  check: Check,
  { lane, pull, secrets }: LaneRecords,
): Promise<void> {
  const { attemptId, issue } = lane;
  for (const [name, selector] of [
    ["attempt", [attemptId]],
    ["issue", [`issue:${String(issue)}`, "--repo", FIXTURE_REPO]],
    ["pull request", onPull(pull)],
  ] as const) {
    const log = await settledLog(stage, ["lane", ...selector], holdsLeakLine);
    checkRules(check, `logs lane by ${name}`, {
      "the lane's attempt and generation are shown":
        log.attempt_id === attemptId && Number(log.generation) >= 1,
      "the lane's secrets are redacted": isScrubbed(
        JSON.stringify(log),
        secrets,
      ),
    });
  }
  const directory = founderPaths().laneLogs;
  const file = join(directory, `${attemptId}.jsonl`);
  const stored = readFileSync(file, "utf8");
  checkRules(check, "logs lane: the stored file", {
    "it is 0600 in a 0700 directory": isPrivate(directory) && isPrivate(file),
    "the lane's secrets are redacted":
      holdsRedactedLeak(stored.trimEnd().split("\n").map(parseLine)) &&
      isScrubbed(stored, secrets),
  });
  await checkUnreadable(stage, check, ["logs lane: the stored file", file]);
}

async function checkTranscript(
  stage: Stage,
  check: Check,
  {
    phase,
    service,
    id,
  }: { phase: string; service: "reviewer" | "qa"; id: string },
): Promise<void> {
  const directory = TRANSCRIPTS[service];
  const file = join(directory, `${id}.jsonl`);
  const owner = USERS[service];
  const owned = [await stage.ownership(directory), await stage.ownership(file)];
  check(
    `${phase}: the transcript is 0600 in a 0700 directory of ${owner}`,
    owned.join() === `${owner} 700 Directory,${owner} 600 Regular File`,
    owned,
  );
  await checkUnreadable(stage, check, [`${phase}: the transcript`, file]);
}

const isTranscribed = (log: Fields) =>
  log.status === "eof" && log.capture_status !== "active" && hasRecords(log);

/** Checks the newest review of a pull request and returns the ID of its job. */
async function checkReviewLog(
  stage: Stage,
  check: Check,
  pull: Pick<Pull, "number">,
): Promise<string> {
  const log = await settledLog(
    stage,
    ["review", ...onPull(pull)],
    isTranscribed,
  );
  const job = jsonRecord(log.job);
  check(
    "logs review: the whole transcript of the pull request's job is shown",
    job.pr === pull.number && job.repo === FIXTURE_REPO,
    job,
  );
  const id = text(job, "job_id");
  await checkTranscript(stage, check, {
    phase: "logs review",
    service: "reviewer",
    id,
  });

  return id;
}

async function checkQaLog(
  stage: Stage,
  check: Check,
  pull: Pick<Pull, "number">,
): Promise<string> {
  const log = await settledLog(stage, ["qa", ...onPull(pull)], isTranscribed);
  const assessment = jsonRecord(log.assessment);
  check(
    "logs qa: the assessment, its screens and its whole transcript are shown",
    assessment.pr === pull.number && rows(log, "screens").length > 0,
    log,
  );
  const id = text(assessment, "assessment_id");
  await checkTranscript(stage, check, { phase: "logs qa", service: "qa", id });

  return id;
}

interface DesignerLane {
  attemptId: string;
  secrets: readonly string[];
}

/** Judges the log that `foreman logs design` printed of a lane that printed its secrets. */
export const designRules = (
  log: Fields,
  { attemptId, secrets }: DesignerLane,
): Rules => ({
  "the designer lane's attempt is shown":
    log.attempt_id === attemptId &&
    isRecord(log.summary) &&
    log.summary.role === "designer",
  "the lane's own output is shown and redacted": holdsLeakLine(log),
  "no capability or token is present": isScrubbed(JSON.stringify(log), secrets),
});

export async function checkDesignLog(
  stage: Stage,
  check: Check,
  lane: DesignerLane,
): Promise<void> {
  const args = ["design", lane.attemptId];
  const log = await settledLog(stage, args, holdsLeakLine);
  checkRules(check, "logs design", designRules(log, lane));
}

async function checkDaemonLogs(stage: Stage, check: Check): Promise<void> {
  for (const [name, path] of [
    ["foremand", join(founderPaths().logs, "foremand.out.log")],
    ["reviewerd", join(LOG_DIR, "reviewerd/reviewerd.log")],
    ["qad", join(LOG_DIR, "qad/qad.log")],
  ] as const) {
    const args = ["logs", "daemon", name, "--tail", "20"];
    const { path: shown, lines } = await stage.foreman(args);
    check(
      `logs daemon: the last lines of ${name} are shown`,
      shown === path &&
        Array.isArray(lines) &&
        lines.length > 0 &&
        lines.length <= 20,
      { shown, lines },
    );
  }
}

async function checkBundle(
  stage: Stage,
  check: Check,
  expected: BundleExpectation,
): Promise<void> {
  await withScratch(async (scratch) => {
    const out = join(scratch, "bundle");
    const command = ["debug-bundle", ...onPull({ number: expected.pull })];
    const report = await stage.foreman([...command, "--out", out]);
    check("debug-bundle: it names its directory", report.path === out, report);
    const phase = "debug-bundle";
    await checkRefusals(stage, check, { phase, command, existing: out });
    checkRules(check, phase, bundleRules(out, expected));
  });
}

const LANE_FILES = ["lane/summary.json", "lane/generations.json"];

/** Checks the records of a lane whose armed pull request it had reviewed itself. */
export async function checkArmedRecords(
  stage: Stage,
  check: Check,
  records: LaneRecords,
): Promise<void> {
  const { lane, pull, secrets } = records;
  await checkLaneLog(stage, check, records);
  const job = await checkReviewLog(stage, check, pull);
  await checkDaemonLogs(stage, check);
  await checkBundle(stage, check, {
    pull: pull.number,
    files: [
      ...LANE_FILES,
      `lane/${lane.attemptId}.jsonl`,
      "reviews/jobs.json",
      `reviews/${job}.jsonl`,
    ],
    secrets,
  });
}

/** Checks the records of a pull request that Visual QA assessed. */
export async function checkVisualRecords(
  stage: Stage,
  check: Check,
  pull: Pull,
): Promise<void> {
  const job = await checkReviewLog(stage, check, pull);
  const assessment = await checkQaLog(stage, check, pull);
  await checkBundle(stage, check, {
    pull: pull.number,
    files: [
      "reviews/jobs.json",
      `reviews/${job}.jsonl`,
      "qa/assessments.json",
      `qa/screens/${assessment}.json`,
      `qa/${assessment}.jsonl`,
    ],
    secrets: [],
  });
}

export async function checkTelemetry(
  stage: Stage,
  check: Check,
  secrets: readonly string[],
): Promise<void> {
  await withScratch(async (scratch) => {
    const phase = "telemetry export";
    const out = join(scratch, "telemetry.jsonl");
    const command = ["telemetry", "export", "--scrub-repo-names"];
    const report = await stage.foreman([...command, "--out", out]);
    await checkRefusals(stage, check, { phase, command, existing: out });
    const content = readFileSync(out, "utf8");
    check(
      `${phase}: no daemon is left out and every record is written`,
      Array.isArray(report.unavailable) &&
        report.unavailable.length === 0 &&
        report.records === content.split("\n").length - 1,
      report,
    );
    check(`${phase}: the file is 0600`, isPrivate(out));
    checkRules(check, phase, telemetryRules(content, secrets));
  });
}

/** Waits for the marker that a lane writes after it recorded its capability, then takes it. */
export async function laneCapability(
  stage: Stage,
  lane: LaunchedLane,
  marker: "pull" | "live" = "pull",
): Promise<string> {
  await until(
    `lane #${String(lane.issue)} to record its capability`,
    async () => (await stage.marker(lane, marker)) !== null,
  );

  return stage.takeCapability(lane.account);
}
