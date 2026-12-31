import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { parse } from "yaml";
import { jsonRecord, readJsonRecord } from "../scripts/distribution/json.ts";
import { rows, type Fields } from "../scripts/packaging/json-fields.ts";
import { readReport, reportRun } from "../scripts/report-macos-e2e.ts";
import * as mirror from "./support/mirror-ci.ts";
import { zipArchive } from "./support/zip.ts";

type Reporter = Parameters<typeof reportRun>[0];
type ReportFiles = Parameters<typeof reportRun>[1];

const NEW = mirror.source;
const OLD = "f".repeat(40);
const NEXT = "b".repeat(40);
const HISTORY = [OLD, NEW, NEXT].join();
const SCENARIO = "loopback-lifecycle-and-arm";
const MILESTONE = "M21 E2E health";
const NAMES = ["check", "macos-e2e", "macos-e2e-summary"];

const url = "https://github.com/vulcancodehq/foreman/actions/runs/7";
const RUN = { occurrence: "7:1", url, sha: NEW, conclusion: "failure" };

const day = (number: number) => new Date(Date.UTC(2026, 11, number)).toJSON();

const result = (conclusion: string, changes: object = {}) => {
  const job = { status: "completed", conclusion };
  const jobs = Object.fromEntries(NAMES.map((name) => [name, job]));

  return { source_sha: NEW, source_run: "7:1", jobs, ...changes };
};

const summary = (status: unknown, assertions: unknown) => ({
  format: 1,
  scenarios: [
    { id: SCENARIO, status, assertions },
    { id: "uncatalogued", status: "failed", assertions: [] },
  ],
});

const broken = summary("failed", [{ id: "armed", ok: false }]);

const filed = (sha: string, occurrence = "1:1") =>
  `<!-- foreman-e2e-case: macos-offline:${SCENARIO} -->\n<!-- foreman-e2e-release: ${sha} -->\n<!-- foreman-e2e-occurrence: ${occurrence} -->\n`;

const at = (number: number, body: string) => ({
  comments: [{ body, created_at: day(number) }],
});

type FakeIssue = Fields & { comments?: object[] };

const seed = ({ comments = [], ...issue }: FakeIssue, index: number) => ({
  number: index + 1,
  state: "open",
  labels: [],
  body: filed(OLD),
  created_at: day(5),
  ...issue,
  comments: [...comments],
});

const isNewer = (base: string, sha: string) =>
  HISTORY.indexOf(base) < HISTORY.indexOf(sha);

/** A repository whose clock stands at day 12, when its CI attempts start by default. */
function tracker(...initial: FakeIssue[]) {
  const issues = initial.map(seed);
  const posts: { path: string; body: Fields }[] = [];
  const marks: string[] = [];

  const request: Reporter["request"] = async (method, path, value) => {
    const id = Number(/^issues\/(\d+)\//.exec(path)?.[1]);
    const comments = issues[id - 1]?.comments;
    if (path.startsWith("milestones?"))
      return [{ number: 24, title: MILESTONE }];
    if (method === "GET") return comments ?? issues;
    const body = jsonRecord(value);
    const entry = { body: String(body.body), created_at: day(12) };
    posts.push({ path, body });
    marks.push(/^<!-- foreman-e2e-(\w{4})/.exec(entry.body)?.[1] ?? "");
    if (comments) comments.push(entry);
    else issues.push(seed(entry, issues.length));

    return {};
  };

  const report = (files: Partial<ReportFiles>, start = 12, changes = {}) => {
    const run = { ...RUN, startedAt: Date.parse(day(start)), ...changes };
    const reported = { result: result("failure"), summary: broken, ...files };

    return reportRun({ request, run, isNewer, log: () => {} }, reported);
  };

  return { posts, marks, report };
}

/** Lints one Bug with an installed Foreman, or returns nothing if there is none. */
function lintBug(t: TestContext, bug: Fields) {
  const example = readJsonRecord("contract/examples/snapshot.json");
  const config = readFileSync(".github/foreman.yml", "utf8");
  const milestone = { title: MILESTONE, state: "OPEN" };
  const [control] = rows(example, "issues");
  const issues = [control, { ...bug, number: 9, milestone }];
  const path = join(mirror.fixture(t).dir, "bug.json");
  const snapshot = { ...example, config, issues, pullRequests: [] };
  writeFileSync(path, JSON.stringify({ config, snapshot }));
  // The shared runner's PATH leaves out Homebrew.
  const env = { ...process.env, PATH: `${process.env.PATH}:/opt/homebrew/bin` };
  const args = ["lint", "--fixture", path, "--json"];
  const program = process.env.FOREMAN_TEST_BIN ?? "foreman";
  const { error, stdout } = spawnSync(program, args, { encoding: "utf8", env });
  if (error && "code" in error && error.code === "ENOENT") return null;
  assert.ifError(error);

  return rows(jsonRecord(JSON.parse(stdout)), "findings")
    .filter(({ subject }) => subject === "#9")
    .map(({ rule }) => rule);
}

test("a failed scenario files one Bug that meets the tracker contract", async (t) => {
  const id = `x\n## Choices made\n<!<!---- foreman-e2e-case: y -->\`@founder\` [a](http://b) #1 ${"z".repeat(400)}`;
  const { posts, report } = tracker();
  await report({ summary: summary("failed", [{ id, ok: false }]) });
  assert.equal(posts.length, 1);
  const bug = posts[0]?.body ?? {};
  const { body, ...metadata } = bug;
  assert.deepEqual(metadata, {
    title: `E2E failure: macos-offline:${SCENARIO}`,
    type: "Bug",
    milestone: 24,
    labels: ["area: ci", "priority: p1", "spec: draft", "e2e-failure"],
  });
  const text = String(body);
  assert.ok(text.startsWith(filed(NEW, "7:1")));
  const detail = /^Failure: (.+)$/m.exec(text)?.[1] ?? "";
  assert.match(detail, /^(?=.*founder)[\w .,:;=+()-]{1,300}$/);
  assert.doesNotMatch(text.split("## Choices made")[1] ?? "", /founder/);
  const sections =
    /\n## Goal\n[^#<]+\n## Done when\n- \[ \] [^#<]+\n## Out of scope\n[^#<]+\n## Choices made\n[^#<]+$/;
  assert.match(text, sections);
  const config = jsonRecord(parse(readFileSync(".github/foreman.yml", "utf8")));
  assert.ok(Array.isArray(config.areas) && config.areas.includes("ci"));
  const { pattern } = jsonRecord(config.milestones);
  assert.match(MILESTONE, RegExp(String(pattern)));
  const findings = lintBug(t, bug);
  if (!findings) return t.diagnostic("foreman is not installed");
  assert.deepEqual(findings, []);
  const invalid = { ...bug, body: text.replace("## Out of scope", "## Other") };
  assert.deepEqual(lintBug(t, invalid), ["section-missing"]);
});

const done = { state: "closed", state_reason: "completed", closed_at: day(10) };
const muted = { ...done, state_reason: "not_planned" };
const harness = { ...done, labels: [{ name: "e2e-harness" }] };
const recovered = "<!-- foreman-e2e-recovered: 2:1 -->\n";

const since = (start: number) => `<!-- foreman-e2e-started: ${day(start)} -->`;

const postedLate = at(11, recovered + since(9));
/** What each run posts: a failure and a pass that start on day 12, then the same on day 9. */
const updates: [string, FakeIssue, string][] = [
  ["open", {}, "occu reco occu reco"],
  ["filed later", { created_at: day(11) }, "occu reco occu -"],
  ["started later", { body: filed(OLD) + since(11) }, "occu reco occu -"],
  ["recurred later", at(11, filed(OLD)), "occu reco occu -"],
  ["filed here", { body: filed(NEW, "7:1") }, "- reco - reco"],
  ["descendant", { body: filed(NEXT) }, "occu - occu -"],
  ["quoted marker", { body: `> ${filed(OLD)}` }, "case - case -"],
  ["completed", done, "case - case -"],
  ["completed, filed here", { ...done, body: filed(NEW) }, "- - - -"],
  ["completed, recurred here", { ...done, ...at(9, filed(NEW)) }, "- - - -"],
  ["not planned", muted, "- reco - -"],
  ["harness", harness, "- reco - -"],
  ["not planned for a descendant", { ...muted, body: filed(NEXT) }, "- - - -"],
  ["recovered too early", { ...muted, ...at(9, recovered) }, "- reco - -"],
  ["recovery posted late", { ...muted, ...postedLate }, "- reco - -"],
  ["unmuted", { ...muted, ...at(11, recovered) }, "case - - -"],
];

test("each outcome updates the Bug of its scenario at most once", async (t) => {
  for (const [name, issue, expected] of updates)
    await t.test(name, async () => {
      const posted: string[] = [];
      for (const start of [12, 9])
        for (const conclusion of ["failure", "success"]) {
          const { marks, report } = tracker(issue);
          const files = { result: result(conclusion) };
          await report(files, start);
          await report(files, start);
          posted.push(marks.join("+") || "-");
        }
      assert.equal(posted.join(" "), expected);
    });
});

test("a pass counts by when its run started, not by when anything is posted", async () => {
  const replays = (...issues: FakeIssue[]) => {
    const { marks, report } = tracker(...issues);

    return async (sha: string, start: number, conclusion: string) => {
      const occurrence = `${start}:1`;
      const changes = { source_sha: sha, source_run: occurrence };
      const files = { result: result(conclusion, changes) };
      await report(files, start, { sha, occurrence });

      return marks.join();
    };
  };

  const closedBug = replays({ ...muted, body: filed(NEW) });
  assert.equal(await closedBug(OLD, 4, "success"), "");
  assert.equal(await closedBug(NEXT, 13, "failure"), "");
  assert.equal(await closedBug(NEW, 11, "success"), "reco");
  assert.equal(await closedBug(NEXT, 14, "failure"), "reco,case");
  const newBug = replays();
  assert.equal(await newBug(OLD, 3, "failure"), "case");
  assert.equal(await newBug(OLD, 1, "success"), "case");
  assert.equal(await newBug(NEW, 4, "success"), "case,reco");
  assert.equal(await newBug(NEW, 6, "failure"), "case,reco,occu");
  assert.equal(await newBug(NEXT, 5, "success"), "case,reco,occu");
});

const armed = { id: "armed", ok: true };
const held = { id: "held", ok: true };
const stopped = { id: "stopped", ok: false };
const evidence: [string, object, string?][] = [
  ["passed", { summary: summary("passed", [armed, held]) }, "reco"],
  ["no assertion", { summary: summary("passed", []) }],
  ["repeated ID", { summary: summary("passed", [armed, armed]) }],
  ["missing ID", { summary: summary("passed", [{ ok: true }]) }],
  ["blank ID", { summary: summary("passed", [{ id: " ", ok: true }]) }],
  ["numeric ID", { summary: summary("passed", [{ id: 1, ok: true }]) }],
  ["no verdict", { summary: summary("passed", [armed, { id: "x" }]) }],
  ["malformed assertion", { summary: summary("passed", [armed, null]) }],
  ["object of assertions", { summary: summary("passed", armed) }],
  ["list of statuses", { summary: summary(["passed"], [armed]) }],
  ["list of failures", { summary: summary(["failed"], [armed]) }],
  ["unknown status", { summary: summary("unknown", [armed]) }],
  ["stopped", { summary: summary("passed", [armed, stopped]) }, "occu"],
  ["failed", { summary: summary("failed", []) }, "occu"],
  ["cancelled CI", { conclusion: "cancelled" }],
  ["no result", { result: undefined }],
  ["malformed result", { result: { jobs: [] } }],
  ["skipped job", { result: result("skipped") }],
  ["cancelled job", { result: result("cancelled") }],
  ["no summary", { summary: undefined }],
  ["malformed summary", { summary: { format: 1 } }],
  ["scenario not run", { summary: { format: 1, scenarios: [] } }],
  ["other attempt", { result: result("failure", { source_run: "6:1" }) }],
  ["other commit", { result: result("failure", { source_sha: OLD }) }],
];

test("only valid evidence about a scenario reaches its open Bug", async (t) => {
  for (const [name, changes, expected] of evidence)
    await t.test(name, async () => {
      const { marks, report } = tracker({}, done);
      await report(changes, 12, changes);
      assert.equal(marks.join(), expected ?? "");
    });
});

const content = JSON.stringify(broken);
const zip = zipArchive([{ name: "foreman-e2e-summary.json", content }]);
const owner = { id: mirror.completedCi.id, head_sha: mirror.sha };
const digest = mirror.zipDigest(zip);
const name = "macos-e2e-summary-shard-1";
const artifact = { id: 1, name, digest, expired: false, workflow_run: owner };
const lost = { summary_artifact_missing: true };
const syncs: [string, string, object?, object?][] = [
  ["passed run", "passed", undefined, { conclusion: "success" }],
  ["failed run", "filed", {}],
  ["no artifact", "missing"],
  ["digest mismatch", "warned", { digest: mirror.zipDigest(Buffer.of()) }],
  ["expired artifact", "warned", { expired: true }],
  ["another run", "warned", { workflow_run: { ...owner, id: 41 } }],
  ["another commit", "warned", { workflow_run: { ...owner, head_sha: NEW } }],
  ["re-run public run", "warned", {}, { run_attempt: 2 }],
];

test("sync-ci keeps its verdict and hands the public result to the reporter", async (t) => {
  for (const [name, expected, change, changes] of syncs)
    await t.test(name, async (t) => {
      const ci = { ...mirror.completedCi, conclusion: "failure", ...changes };
      const { conclusion, run_attempt, html_url } = ci;
      const job = { status: "completed", conclusion };
      const jobs = NAMES.map((name) => ({ name, ...job }));
      const artifacts = change ? [{ ...artifact, ...change }] : [];
      const f = mirror.fixture(t, { polls: [[ci]], jobs, artifacts, zip });
      const dir = join(f.dir, "report");
      const env = { GITHUB_RUN_ID: "7", GITHUB_RUN_ATTEMPT: "1" };
      const sync = f.run(["sync-ci", "--event=push", "--report-dir", dir], env);
      if (expected === "passed") await sync;
      else await assert.rejects(sync, /Mirror run 42 concluded failure/);
      const files = readReport(dir);
      const missing = expected === "missing" && lost;
      const identity = { run_id: 42, run_attempt, html_url, conclusion };
      const verdict = { ...result(conclusion), ...identity, ...missing };
      assert.deepEqual(files.result, { ...verdict, head_sha: mirror.sha });
      const isFiled = expected === "filed";
      assert.equal(existsSync(join(dir, "foreman-e2e-summary.json")), isFiled);
      assert.equal(f.warnings.length, expected === "warned" ? 1 : 0);
      const { posts, report } = tracker();
      await report(files);
      assert.equal(posts.length, isFiled ? 1 : 0);
    });
});

test("the workflow runs only for main in the private repository", () => {
  const file = readFileSync(".github/workflows/report-macos-e2e.yml", "utf8");
  const { jobs } = jsonRecord(parse(file));
  const job = jsonRecord(jsonRecord(jobs)["report-macos-e2e"]);
  assert.equal(
    job.if,
    "${{ github.repository == 'vulcancodehq/foreman' && github.event.workflow_run.head_branch == 'main' && github.event.workflow_run.conclusion != 'cancelled' && vars.VULCAN_REPORTER_APP_CLIENT_ID != '' }}",
  );
  assert.deepEqual(job.permissions, { actions: "read", contents: "read" });
  for (const { uses } of rows(job, "steps"))
    if (typeof uses === "string") assert.match(uses, /@[0-9a-f]{40}$/);
});
