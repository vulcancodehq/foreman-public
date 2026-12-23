import assert from "node:assert/strict";
import type { CandidatePublicationRecord } from "../../scripts/packaging/release-records.ts";
import { hostRelease, type HostRelease } from "./release-host.ts";
import {
  promoter,
  type HeldRelease,
  type Scenario,
} from "./release-promotion.ts";
import {
  changedBaselines,
  driftedReleases,
  movedBaselines,
  releaseTag,
  requestIds,
} from "./release-publication.ts";

type Change = (scenario: Scenario) => unknown;

const other = "9".repeat(40);
const otherSha256 = "0".repeat(64);
const [, otherRequest = ""] = requestIds;

const execution = ({ evidence }: Scenario) => {
  assert.ok(evidence.execution);

  return evidence.execution;
};

const cleanup = ({ evidence }: Scenario) => {
  assert.ok(evidence.cleanup);

  return evidence.cleanup;
};

const first = <T>([item]: T[]): T => {
  assert.ok(item !== undefined);

  return item;
};

const download = (s: Scenario, slot: "candidate" | "previous" = "candidate") =>
  first(execution(s).downloaded_assets[slot]);

const jobNamed = ({ jobs }: Scenario, name: string) =>
  first(jobs.filter((job) => job.name === name));

const select = ({ evidence }: Scenario, suites: string[]) => {
  evidence.triage.selected_suites = suites;
};

const set = (change: object) => (target: object) =>
  Object.assign(target, change);

const rows = (
  pick: (s: Scenario) => object,
  changes: Record<string, object>,
): Record<string, Change> =>
  Object.fromEntries(
    Object.entries(changes).map(([name, change]) => [
      name,
      (s: Scenario) => set(change)(pick(s)),
    ]),
  );

export const refusedRuns: Record<string, Change> = {
  ...rows(({ run }) => run, {
    "another run ID": { id: 1 },
    "another workflow": { path: ".github/workflows/pr-title.yml" },
    "another branch": { head_branch: "feature" },
    "manual run": { event: "workflow_dispatch" },
    "second attempt": { run_attempt: 2 },
    "failed run": { conclusion: "failure" },
    "cancelled run": { conclusion: "cancelled" },
    "timed out run": { conclusion: "timed_out" },
    "malformed head": { head_sha: "main" },
  }),
  ...rows(({ run }) => run.repository, {
    "another repository ID": { id: 1391417349 },
    "another repository name": { full_name: "fork/foreman-sandbox" },
  }),
  ...rows(({ run }) => run.actor, {
    "another actor": { id: 1 },
    "human actor": { type: "User" },
  }),
  ...rows(({ run }) => run.triggering_actor, {
    "another triggering actor": { id: 1 },
    "human triggering actor": { type: "User" },
  }),
  "cancelled job": (s) => (jobNamed(s, "alert-hold").conclusion = "cancelled"),
  "unfinished job": (s) => (jobNamed(s, "alert-hold").status = "in_progress"),
  "failed triage": (s) => (jobNamed(s, "triage").conclusion = "failure"),
  "failed evidence": (s) => (jobNamed(s, "evidence").conclusion = "failure"),
  "failed tier-3": (s) => (jobNamed(s, "tier-3").conclusion = "failure"),
  "missing evidence job": (s) =>
    (s.jobs = s.jobs.filter(({ name }) => name !== "evidence")),
  "duplicate tier-3 job": (s) => s.jobs.push(jobNamed(s, "tier-3")),
  "truncated job list": (s) => (s.omitted = 1),
};

export const refusedArtifacts: Record<string, Change> = {
  "missing artifact": (s) => (s.artifacts = 0),
  "duplicate artifact": (s) => (s.artifacts = 2),
  "expired artifact": ({ artifact }) => (artifact.expired = true),
  "artifact of another run": ({ artifact }) => (artifact.workflow_run.id = 1),
  "artifact of another commit": ({ artifact }) =>
    (artifact.workflow_run.head_sha = other),
  "artifact without a digest": (s) => (s.digest = null),
  "changed ZIP": (s) => (s.digest = `sha256:${otherSha256}`),
  "extra file": (s) => s.entries.push({ name: "extra.json", content: "{}" }),
  "path traversal": (s) =>
    s.entries.push({ name: "../evidence.json", content: "{}" }),
  "second evidence file": (s) =>
    s.entries.push({ name: "evidence.json", content: "{}" }),
  "linked evidence file": (s) => (s.linked = true),
  "rerun during the download": (s) =>
    (s.downloading = () => (s.run.run_attempt = 2)),
  "run restarted during the download": (s) =>
    (s.downloading = () => (s.run.status = "queued")),
  "another commit during the download": (s) =>
    (s.downloading = () => (s.run.head_sha = other)),
  "another trigger during the download": (s) =>
    (s.downloading = () => (s.run.triggering_actor.id = 1)),
  "undeclared field": ({ evidence }) => set({ note: "x" })(evidence),
  "undeclared nested field": ({ evidence }) =>
    set({ note: "x" })(evidence.triage),
};

/** Evidence that authorizes neither route. */
export const refusedIntents: Record<string, Change> = {
  ...rows(({ evidence }) => evidence, {
    "diagnostic run": { promote: false },
    "simulated failure": { simulate_failure: true },
    "cancelled evidence": { cancelled: true },
    "another evidence version": { schema_version: 2 },
    "another evidence repository": { repository_id: 1391417349 },
    "another evidence workflow": { workflow: ".github/workflows/reaper.yml" },
    "another evidence run": { sandbox_run_id: 1 },
    "another evidence attempt": { sandbox_run_attempt: 2 },
    "another evidence commit": { sandbox_head_sha: other },
    "manual event": { event_name: "workflow_dispatch" },
    "another action": { event_action: "promote" },
    "another sender": { sender: { id: 1, type: "Bot" } },
    "human sender": { sender: { id: 333349492, type: "User" } },
    "another evidence actor": { actor_id: 1 },
    "another evidence triggering actor": { triggering_actor_id: 1 },
    "unsuccessful triage": { triage_result: "failure" },
    "failed tier-3 evidence": { tier3_result: "failure" },
    "another candidate": { candidate_release: "v0.1.1" },
    "another previous release": { previous_release: "v0.0.8" },
    "another request": { request_id: otherRequest },
    "no request": { request_id: null },
    "another manifest": { manifest_digest: otherSha256 },
  }),
  ...rows(({ evidence }) => evidence.triage, {
    "another triaged candidate": { candidate_release: "v0.1.1" },
    "another triaged baseline": { previous_release: "v0.0.8" },
    "suite override": { override: "upgrade-doctor" },
    "skipped upgrade": { skip_upgrade: true },
    "missing evaluator": { floor_source: "fallback_missing_evaluator" },
    "candidate evaluator": { evaluator_ref: "refs/tags/v0.1.0" },
    "nonexistent evaluator commit": { evaluator_commit_sha: "0".repeat(40) },
  }),
  "Playwright setup that contradicts the selection": ({ evidence }) =>
    (evidence.triage.needs_playwright = !evidence.triage.needs_playwright),
};

export const refusedSelections: Record<string, Change> = {
  "live run marked exempt": ({ evidence }) => (evidence.triage.skip_e2e = true),
  "live run without a tier-3 job": (s) =>
    (jobNamed(s, "tier-3").conclusion = "skipped"),
  "floor below main": ({ impact }) =>
    impact.floor_suites.push("restart-and-catchup"),
  "selection below the sandbox floor": ({ evidence }) =>
    evidence.triage.floor_suites.push("restart-and-catchup"),
  "selection below main": (s) => {
    select(s, ["upgrade-doctor"]);
    execution(s).suites.length = 1;
    execution(s).delegated_acceptance = null;
  },
  "selection out of order": (s) => {
    s.evidence.triage.selected_suites.reverse();
    execution(s).suites.reverse();
  },
  "unknown suite": (s) => {
    s.evidence.triage.selected_suites.push("invented");
    execution(s).suites.push({
      ...first(execution(s).suites),
      id: "invented",
    });
  },
  "unmapped file on main without every suite": ({ impact }) =>
    impact.unmapped_files.push("scripts/new.ts"),
  "unmapped file in the sandbox without every suite": ({ evidence }) =>
    evidence.triage.unmapped_files.push("scripts/new.ts"),
};

const refusedCounts = (
  subject: string,
  pick: (s: Scenario) => object,
): Record<string, Change> =>
  rows(pick, {
    [`${subject} without assertions`]: { assertion_count: 0 },
    [`${subject} with a failed assertion`]: { failed_count: 1 },
  });

export const refusedExecutions: Record<string, Change> = {
  "missing execution": ({ evidence }) => (evidence.execution = null),
  "missing cleanup": ({ evidence }) => (evidence.cleanup = null),
  ...rows(execution, {
    "failed execution": { ok: false },
    "another run tag": { run_id: "e2e-run-2" },
    "another executed manifest": { manifest_digest: otherSha256 },
    "another executed request": { request_id: otherRequest },
    "another executed run": { sandbox_run_id: 1 },
    "another executed attempt": { sandbox_run_attempt: 2 },
    "wrong candidate version": { observed_candidate_version: "0.0.9" },
    "wrong previous version": { observed_previous_version: "0.1.0" },
    "unobserved previous version": { observed_previous_version: null },
    "missing delegated acceptance": { delegated_acceptance: null },
  }),
  ...rows(cleanup, {
    "failed cleanup": { ok: false },
    "cleanup of another run tag": { run_tag: "e2e-run-2" },
    "cleanup of another run": { sandbox_run_id: 1 },
    "cleanup of another attempt": { sandbox_run_attempt: 2 },
  }),
  ...rows((s) => first(execution(s).suites), {
    "failed suite": { status: "failed" },
    "skipped suite": { status: "skipped" },
    "another suite": { id: "restart-and-catchup" },
  }),
  ...refusedCounts("suite", (s) => first(execution(s).suites)),
  ...rows((s) => execution(s).delegated_acceptance ?? {}, {
    "failed delegated acceptance": { ok: false },
  }),
  ...refusedCounts(
    "delegated acceptance",
    (s) => execution(s).delegated_acceptance ?? {},
  ),
  "missing suite": (s) => execution(s).suites.pop(),
  "executed out of order": (s) => execution(s).suites.reverse(),
  "candidate SHA-256": (s) => (download(s).sha256 = otherSha256),
  "candidate asset ID": (s) => (download(s).id = 1),
  "candidate asset size": (s) => (download(s).size += 1),
  "previous SHA-256": (s) => (download(s, "previous").sha256 = otherSha256),
  "unlisted asset": (s) => (download(s).name = "stray.tar.gz"),
  "missing candidate archive": (s) =>
    execution(s).downloaded_assets.candidate.shift(),
  "missing previous archive": (s) =>
    execution(s).downloaded_assets.previous.shift(),
  "repeated download": (s) =>
    execution(s).downloaded_assets.candidate.push(download(s)),
};

/** Repository changes that must stop a promotion whose sandbox evidence is sound. */
export const refusedStates: Record<string, (p: HeldRelease) => unknown> = {
  ...driftedReleases,
  ...changedBaselines,
  ...movedBaselines,
  "already published": ({ release }) => (release.prerelease = false),
  "already latest": ({ host }) => host.catalog.promote(releaseTag),
  "returned to draft": ({ release }) => (release.draft = true),
  "mutable release": ({ release }) => (release.immutable = false),
  "release replaced under its tag": ({ host, release }) => {
    release.tag_name = "v0.1.1";
    host.catalog.releases.push(
      hostRelease({ ...release, id: 8, tag_name: releaseTag }),
    );
  },
  "missing candidate record": ({ setState }) =>
    setState((state) => ({ ...state, candidate: null })),
  "expired request": ({ clock }) => (clock.hour = 58),
};

/** Candidate records that must stop a promotion even when the evidence matches them. */
export const refusedRecords: Record<
  string,
  Partial<CandidatePublicationRecord>
> = {
  "bypassed candidate": { status: "bypassed_latest" },
  "promoted candidate": { status: "promoted" },
  "candidate recorded mutable": { immutable: false },
  "another recorded tag object": { tag_object_sha: other },
  "another recorded commit": { release_commit_sha: other },
};

export const changeRecord = (
  { setState }: HeldRelease,
  change: Partial<CandidatePublicationRecord>,
) =>
  setState(({ draft, candidate }) => ({
    draft,
    candidate: candidate && { ...candidate, ...change },
  }));

const reportedLatest =
  (change: Partial<HostRelease>) =>
  ({ host }: HeldRelease) =>
  (release: HostRelease) => {
    host.catalog.latest = { ...release, ...change };
  };

/** What can follow the release update without proving that it took effect. */
export const unconfirmedReleases: Record<
  string,
  (p: HeldRelease) => (release: HostRelease) => void
> = {
  "connection lost": () => () => {
    throw new Error("connection lost");
  },
  "no latest release":
    ({ host }) =>
    () =>
      (host.catalog.latest = undefined),
  "another release": reportedLatest({ id: 5, tag_name: "v0.0.9" }),
  "another release ID": reportedLatest({ id: 8 }),
  "another tag": reportedLatest({ tag_name: "v0.1.1" }),
  "still a prerelease": reportedLatest({ prerelease: true }),
  "still a draft": reportedLatest({ draft: true }),
};

/** Ways an exempt run can contradict itself or main. */
export const refusedExemptions: Record<string, Change> = {
  "main requires a suite": ({ impact }) =>
    impact.floor_suites.push("upgrade-doctor"),
  "main has an unmapped file": ({ impact }) =>
    impact.unmapped_files.push("scripts/new.ts"),
  "the sandbox has an unmapped file": ({ evidence }) =>
    evidence.triage.unmapped_files.push("scripts/new.ts"),
  "the sandbox floor is not empty": ({ evidence }) =>
    evidence.triage.floor_suites.push("upgrade-doctor"),
  "suites were selected": ({ evidence }) =>
    evidence.triage.selected_suites.push("upgrade-doctor"),
  "triage did not claim an exemption": ({ evidence }) =>
    (evidence.triage.skip_e2e = false),
  "tier-3 ran": (s) => (jobNamed(s, "tier-3").conclusion = "success"),
  "tier-3 ran without suites": (s) => {
    jobNamed(s, "tier-3").conclusion = "success";
    s.evidence.tier3_result = "success";
    s.evidence.triage.skip_e2e = false;
    Object.assign(s.evidence, s.receipts([]));
  },
  "an execution receipt is present": ({ evidence, receipts }) =>
    (evidence.execution = receipts([]).execution),
  "a cleanup receipt is present": ({ evidence, receipts }) =>
    (evidence.cleanup = receipts([]).cleanup),
};

/** Changes that take a receipt outside the shared contract. */
export const foreignReceipts = [
  { note: "unknown" },
  { schema_version: 2 },
  { repository: "vulcancodehq/foreman-sandbox" },
  { version: "0.1.1" },
  { request_id: "1" },
  { manifest_digest: "abc" },
  { route: "manual" },
  { sandbox_run_attempt: 2 },
  { sandbox_artifact_digest: "a".repeat(64) },
  { promoted_at: "2026-12-23" },
  { promoter: { ...promoter, workflow: ".github/workflows/ci.yml" } },
  { promoter: { ...promoter, ref: "refs/heads/feature" } },
];
