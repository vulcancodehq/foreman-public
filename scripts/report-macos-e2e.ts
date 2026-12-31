import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { isRecord, jsonRecord } from "./distribution/json.ts";
import { planScenarios, type ScenarioId } from "./macos-e2e/lib/plan.ts";
import { GIT_SHA_RE } from "./packaging/github-api.ts";
import {
  matching,
  oneOf,
  positiveInteger,
  rows,
  type Fields,
} from "./packaging/json-fields.ts";

const REPOSITORY = "vulcancodehq/foreman";
const MILESTONE = "M21 E2E health";
const LABELS = ["area: ci", "priority: p1", "spec: draft", "e2e-failure"];
const SCENARIOS = planScenarios([], "all");

interface CiRun {
  /** `<run_id>:<attempt>` of the private CI run. */
  occurrence: string;
  /** When this attempt started, in epoch milliseconds. */
  startedAt: number;
  url: string;
  sha: string;
  conclusion: string;
}

type Failure = { scenario: ScenarioId; status: "failed"; detail: string };
type Outcome = { scenario: ScenarioId; status: "passed" } | Failure;

/** Parsed report files. A missing or malformed one is `undefined`. */
type ReportFiles = { result: unknown; summary: unknown };

/** Calls the GitHub REST API under `repos/vulcancodehq/foreman/`. */
type Request = (verb: string, path: string, body?: object) => Promise<unknown>;

interface Reporter {
  run: CiRun;
  request: Request;
  /** Whether `sha` is a strict descendant of `base`. */
  isNewer: (base: string, sha: string) => boolean;
  log: (line: string) => void;
}

/** Reduces text from a public run to one line without Markdown, HTML, mentions or references. */
const plainText = (value: string) =>
  value.replace(/[^\w.,:;=+()-]+/g, " ").trim();

const text = (value: unknown) => (typeof value === "string" ? value : "");

/** Whether every assertion held, under an ID that no other one has. */
function allHeld(assertions: unknown): boolean {
  if (!Array.isArray(assertions) || assertions.length === 0) return false;
  const ids = new Set<string>();
  for (const assertion of assertions as unknown[]) {
    if (!isRecord(assertion) || assertion.ok !== true) return false;
    const { id } = assertion;
    if (typeof id !== "string" || id.trim() === "" || ids.has(id)) return false;
    ids.add(id);
  }

  return true;
}

function scenarioOutcome(scenario: ScenarioId, reports: Fields[]): Outcome[] {
  const failed = reports
    .flatMap(({ assertions }): unknown[] =>
      Array.isArray(assertions) ? assertions : [],
    )
    .filter(isRecord)
    .filter(({ ok }) => ok === false);
  if (failed.length > 0 || reports.some(({ status }) => status === "failed")) {
    const ids = failed.map(({ id }) => text(id)).join(", ");
    const detail = plainText(ids).slice(0, 300) || "no assertion was recorded";

    return [{ scenario, status: "failed", detail }];
  }
  const [report] = reports;
  if (reports.length !== 1 || report?.status !== "passed") return [];

  return allHeld(report.assertions) ? [{ scenario, status: "passed" }] : [];
}

function summaryOutcomes(summary: unknown): Outcome[] {
  const record = jsonRecord(summary);
  oneOf(record, "format", [1]);
  const reports = Map.groupBy(rows(record, "scenarios"), ({ id }) => id);

  return SCENARIOS.flatMap((id) => scenarioOutcome(id, reports.get(id) ?? []));
}

const jobConclusion = (job: unknown) =>
  isRecord(job) && job.status === "completed" ? text(job.conclusion) : "";

/** Decides which scenarios a CI run proves passed or failed, or says why it proves nothing. */
function classify(run: CiRun, files: ReportFiles): Outcome[] | string {
  const { result, summary } = files;
  if (run.conclusion === "cancelled") return "CI was cancelled";
  if (!isRecord(result) || !isRecord(result.jobs))
    return "the mirror CI result is missing or invalid";
  if (result.source_run !== run.occurrence || result.source_sha !== run.sha)
    return "the mirror CI result belongs to another run or attempt";
  const e2e = jobConclusion(result.jobs["macos-e2e"]);
  if (["", "skipped", "cancelled"].includes(e2e))
    return "macos-e2e did not finish";
  const verified = jobConclusion(result.jobs["macos-e2e-summary"]);
  if ([e2e, verified].every((conclusion) => conclusion === "success"))
    return SCENARIOS.map((scenario) => ({ scenario, status: "passed" }));
  try {
    return summaryOutcomes(summary);
  } catch {
    return "the macOS E2E summary is missing or invalid";
  }
}

const caseId = (scenario: ScenarioId) => `macos-offline:${scenario}`;

const marker = (name: string, value: string) =>
  `<!-- foreman-e2e-${name}: ${value} -->`;

const RELEASE_RE = /^<!-- foreman-e2e-release: ([0-9a-f]{40}) -->$/m;
const STARTED_RE = /^<!-- foreman-e2e-started: (\d{4}-[\dT:.-]+Z) -->$/m;
const RECOVERED = "<!-- foreman-e2e-recovered: ";

const startedMarker = ({ startedAt }: CiRun) =>
  marker("started", new Date(startedAt).toISOString());

const bugBody = ({ scenario, detail }: Failure, run: CiRun) =>
  `${marker("case", caseId(scenario))}
${marker("release", run.sha)}
${marker("occurrence", run.occurrence)}
${startedMarker(run)}

## Goal
Make the offline macOS E2E scenario \`${scenario}\` pass again. It failed on \`main\` at ${run.sha} in ${run.url}.

Failure: ${detail}

## Done when
- [ ] Offline macOS E2E scenario \`${scenario}\` passes on \`main\` without regressions.

## Out of scope
- Other E2E scenarios and tracks, which have their own Bugs.

## Choices made
- The reporter comments on this Bug when the scenario fails again or recovers, and never closes it.
`;

const parseEntry = (record: Fields) => {
  const body = text(record.body);
  const started = STARTED_RE.exec(body)?.[1] ?? text(record.created_at);

  return {
    body,
    /** The commit that failed, if this records a failure. */
    release: RELEASE_RE.exec(body)?.[1],
    /** When the attempt that this records started, or else when it was posted. */
    startedAt: Date.parse(started),
  };
};

const parseIssue = (record: Fields) => ({
  ...parseEntry(record),
  number: positiveInteger(record, "number"),
  isOpen: oneOf(record, "state", ["open", "closed"]) === "open",
  /** Whether a failure needs an explicit pass after the closure to count again. */
  isMuted:
    record.state_reason === "not_planned" ||
    rows(record, "labels").some(({ name }) => name === "e2e-harness"),
  closedAt: Date.parse(text(record.closed_at)) || 0,
});

type Entry = ReturnType<typeof parseEntry>;
type Issue = ReturnType<typeof parseIssue>;

async function pages(request: Request, path: string): Promise<Fields[]> {
  const found: Fields[] = [];
  for (let page = 1; ; page++) {
    const batch = await request("GET", `${path}per_page=100&page=${page}`);
    if (!Array.isArray(batch)) throw new Error("Expected a GitHub API array");
    found.push(...batch.map(jsonRecord));
    if (batch.length < 100) return found;
  }
}

async function fileBug({ request, run }: Reporter, failure: Failure) {
  const milestones = await pages(request, "milestones?state=open&");
  const milestone = milestones.find(({ title }) => title === MILESTONE);
  if (!milestone) throw new Error(`Milestone ${MILESTONE} is not open`);
  await request("POST", "issues", {
    title: `E2E failure: ${caseId(failure.scenario)}`,
    body: bugBody(failure, run),
    type: "Bug",
    milestone: positiveInteger(milestone, "number"),
    labels: LABELS,
  });

  return "filed a Bug";
}

/** Whether this outcome is new evidence, given everything recorded on its Bug. */
function isNews(
  { run: { startedAt, sha }, isNewer }: Reporter,
  { status }: Outcome,
  [issue, ...comments]: [Issue, ...Entry[]],
): boolean {
  const failures = [issue, ...comments].filter(({ release }) => release);
  const releases = failures.flatMap(({ release }) => release ?? []);
  const hasRecovered = comments.some(
    (entry) =>
      entry.body.startsWith(RECOVERED) && entry.startedAt > issue.closedAt,
  );
  if (status === "failed")
    return (
      issue.isOpen ||
      ((!issue.isMuted || (hasRecovered && startedAt > issue.closedAt)) &&
        releases.every((release) => isNewer(release, sha)))
    );
  const known = [issue, ...failures].map((entry) => entry.startedAt);

  return (
    (issue.isOpen || (issue.isMuted && !hasRecovered)) &&
    startedAt > Math.max(issue.closedAt, ...known) &&
    !releases.some((release) => isNewer(sha, release))
  );
}

async function report(reporter: Reporter, outcome: Outcome, issue?: Issue) {
  const { request, run } = reporter;
  const hasFailed = outcome.status === "failed";
  if (!issue) return hasFailed ? fileBug(reporter, outcome) : "passed";
  const path = `issues/${issue.number}/comments`;
  const comments = (await pages(request, `${path}?`)).map(parseEntry);
  if (!isNews(reporter, outcome, [issue, ...comments]))
    return `${outcome.status}, which #${issue.number} already covers`;
  if (hasFailed && !issue.isOpen) return fileBug(reporter, outcome);
  const first = marker(hasFailed ? "occurrence" : "recovered", run.occurrence);
  if ([issue, ...comments].some(({ body }) => body.includes(first)))
    return `already reported on #${issue.number}`;
  const where = `on \`main\` at ${run.sha} in ${run.url}.`;
  const note = hasFailed
    ? `${marker("release", run.sha)}\n${startedMarker(run)}\n\nFailed again ${where}\n\nFailure: ${outcome.detail}`
    : `${startedMarker(run)}\n\nPassed ${where}`;
  await request("POST", path, { body: `${first}\n${note}` });

  return `commented on #${issue.number}`;
}

export async function reportRun(reporter: Reporter, files: ReportFiles) {
  const { request, run, log } = reporter;
  const outcomes = classify(run, files);
  if (typeof outcomes === "string")
    return log(`Nothing to report: ${outcomes}`);
  const issues = (await pages(request, "issues?labels=e2e-failure&state=all&"))
    .filter((record) => !("pull_request" in record))
    .map(parseIssue)
    .sort((left, right) => right.number - left.number);
  for (const outcome of outcomes) {
    const first = marker("case", caseId(outcome.scenario));
    const known = issues.filter(({ body }) => body.startsWith(first));
    const issue = known.find(({ isOpen }) => isOpen) ?? known[0];
    const action = await report(reporter, outcome, issue);
    log(`${caseId(outcome.scenario)}: ${action}`);
  }
}

function readJson(path: string): unknown {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return undefined;
  }
}

export const readReport = (dir: string): ReportFiles => ({
  result: readJson(join(dir, "mirror-ci-result.json")),
  summary: readJson(join(dir, "foreman-e2e-summary.json")),
});

const githubRequest =
  (token: string): Request =>
  async (method, path, body) => {
    const url = `https://api.github.com/repos/${REPOSITORY}/${path}`;
    const response = await fetch(url, {
      method,
      headers: { Authorization: `Bearer ${token}` },
      ...(body && { body: JSON.stringify(body) }),
      signal: AbortSignal.timeout(30_000),
    });
    if (!response.ok)
      throw new Error(`GitHub ${method} ${path} returned ${response.status}`);

    return response.json() as Promise<unknown>;
  };

function isNewer(base: string, sha: string): boolean {
  const args = ["merge-base", "--is-ancestor", base, sha];
  const { status } = spawnSync("git", args);
  if (status === null) throw new Error("git is unavailable");

  return status === 0 && base !== sha;
}

async function main(env: NodeJS.ProcessEnv): Promise<void> {
  const id = matching(env, "RUN_ID", /^[1-9]\d*$/);
  const attempt = matching(env, "RUN_ATTEMPT", /^[1-9]\d*$/);
  const run = {
    occurrence: `${id}:${attempt}`,
    startedAt: Date.parse(matching(env, "RUN_STARTED_AT", /^\d{4}-.+Z$/)),
    url: matching(env, "RUN_URL", /^https:\/\/github\.com\/[\w./-]+$/),
    sha: matching(env, "HEAD_SHA", GIT_SHA_RE),
    conclusion: matching(env, "WORKFLOW_CONCLUSION", /^\w+$/),
  };
  const request = githubRequest(matching(env, "GITHUB_TOKEN", /./));
  const files = readReport(matching(env, "REPORT_DIR", /./));
  await reportRun({ request, isNewer, log: console.log, run }, files);
}

if (import.meta.main) await main(process.env);
