import assert from "node:assert/strict";
import type { evaluateTrustedRange } from "../triage-impact.ts";
import { expectFields } from "./json-fields.ts";
import type { PromotionRoute } from "./promotion-record.ts";
import type {
  BaselineTransition,
  CandidatePublicationRecord,
  ReleaseAssetRecord,
} from "./release-records.ts";
import type { VerificationEvidence } from "./sandbox-evidence.ts";

export type TrustedImpact = Pick<
  ReturnType<typeof evaluateTrustedRange>,
  "suites" | "floor_suites" | "unmapped_files"
>;

const VISUAL_SUITE = "visual-qa-and-pr-check";

export interface PromotionTerms {
  candidate: CandidatePublicationRecord;
  manifest_digest: string;
  trusted: TrustedImpact;
}

/** Refuses a first release, which no sandbox run can compare with a previous one. */
export function approvedBaseline({
  tag,
  baseline_transition,
}: CandidatePublicationRecord): Exclude<BaselineTransition, { mode: "none" }> {
  assert.ok(
    baseline_transition.mode !== "none",
    `${tag} has no approved baseline and needs a manual promotion`,
  );

  return baseline_transition;
}

function assertIntent(
  evidence: VerificationEvidence,
  candidate: CandidatePublicationRecord,
  manifest_digest: string,
): void {
  const { tag, request_id } = candidate;
  const releases = {
    candidate_release: tag,
    previous_release: approvedBaseline(candidate).tag,
  };
  expectFields("Sandbox evidence", evidence, {
    ...releases,
    promote: true,
    simulate_failure: false,
    cancelled: false,
    request_id,
    manifest_digest,
  });
  expectFields("Sandbox triage", evidence.triage, {
    ...releases,
    override: "auto",
    skip_upgrade: false,
    floor_source: "impact_map",
    evaluator_ref: "refs/heads/main",
    needs_playwright: evidence.triage.selected_suites.includes(VISUAL_SUITE),
  });
}

function assertCoverage(
  {
    floor_suites,
    selected_suites,
    unmapped_files,
  }: VerificationEvidence["triage"],
  trusted: TrustedImpact,
): void {
  const unmapped = trusted.unmapped_files.length + unmapped_files.length > 0;
  const floor = unmapped ? trusted.suites : trusted.floor_suites;
  for (const [name, suites, required] of [
    ["floor", floor_suites, floor],
    ["selected", selected_suites, [...floor, ...floor_suites]],
  ] as const) {
    assert.deepEqual(
      suites,
      trusted.suites.filter((suite) => suites.includes(suite)),
      `The sandbox ${name} suites are not in the order of the impact map`,
    );
    assert.deepEqual(
      required.filter((suite) => !suites.includes(suite)),
      [],
      `The sandbox ${name} suites omit suites that main requires`,
    );
  }
}

function assertExemption(
  { triage, execution, cleanup }: VerificationEvidence,
  trusted: TrustedImpact,
): void {
  for (const [source, { floor_suites, unmapped_files }] of [
    ["main", trusted],
    ["the sandbox", triage],
  ] as const)
    assert.ok(
      !floor_suites.length && !unmapped_files.length,
      `The impact map evaluated by ${source} does not exempt this release`,
    );
  expectFields("Sandbox triage", triage, {
    skip_e2e: true,
    selected_suites: [],
  });
  assert.ok(
    execution === null && cleanup === null,
    "An exempt release has an execution or cleanup receipt",
  );
}

function assertPassed(
  subject: string,
  counts: { assertion_count: number; failed_count: number },
): void {
  assert.ok(
    counts.assertion_count > 0 && counts.failed_count === 0,
    `${subject} has failed assertions or none at all`,
  );
}

function assertDownloads(
  version: string,
  downloads: ReleaseAssetRecord[],
  authorized: ReleaseAssetRecord[],
): void {
  const names = downloads.map(({ name }) => name);
  assert.equal(
    new Set(names).size,
    names.length,
    `The sandbox lists a ${version} download twice`,
  );
  for (const download of downloads)
    assert.deepEqual(
      download,
      authorized.find(({ name }) => name === download.name),
      `The sandbox tested unauthorized bytes of ${download.name}`,
    );
  const required = [
    `foreman-${version}-aarch64-apple-darwin.tar.gz`,
    `foreman-distribution-${version}.tar.gz`,
  ].flatMap((archive) => [archive, `${archive}.sha256`]);
  assert.deepEqual(
    required.filter((name) => !names.includes(name)),
    [],
    `The sandbox did not verify every ${version} archive`,
  );
}

function assertSuites(
  {
    suites,
    delegated_acceptance,
  }: NonNullable<VerificationEvidence["execution"]>,
  selected: string[],
): void {
  assert.deepEqual(
    suites.map(({ id }) => id),
    selected,
    "The executed suites differ from the selected suites",
  );
  for (const suite of suites) {
    expectFields(`Suite ${suite.id}`, suite, { status: "passed" });
    assertPassed(`Suite ${suite.id}`, suite);
  }
  assert.equal(
    delegated_acceptance !== null,
    selected.includes(VISUAL_SUITE),
    "Delegated acceptance must run exactly when its suite is selected",
  );
  if (delegated_acceptance) {
    expectFields("Delegated acceptance", delegated_acceptance, { ok: true });
    assertPassed("Delegated acceptance", delegated_acceptance);
  }
}

function assertLiveRun(
  evidence: VerificationEvidence,
  candidate: CandidatePublicationRecord,
): void {
  const { triage, execution, cleanup, run_tag } = evidence;
  const { selected_suites: selected } = triage;
  const { version, assets } = candidate;
  const baseline = approvedBaseline(candidate);
  const previous = baseline.tag.slice(1);
  assert.ok(selected.length, "A live run must select at least one suite");
  expectFields("Sandbox triage", triage, { skip_e2e: false });
  assert.ok(execution && cleanup, "A live run needs both of its receipts");
  const receipt = {
    ok: true,
    sandbox_run_id: evidence.sandbox_run_id,
    sandbox_run_attempt: evidence.sandbox_run_attempt,
  };
  expectFields("Sandbox execution", execution, {
    ...receipt,
    run_id: run_tag,
    manifest_digest: evidence.manifest_digest,
    request_id: evidence.request_id,
    observed_candidate_version: version,
    observed_previous_version: selected.includes("upgrade-doctor")
      ? previous
      : null,
  });
  expectFields("Sandbox cleanup", cleanup, { ...receipt, run_tag });
  const { downloaded_assets } = execution;
  assertDownloads(version, downloaded_assets.candidate, assets);
  assertDownloads(previous, downloaded_assets.previous, baseline.assets);
  assertSuites(execution, selected);
}

/** The single gate for both routes. Returns the only route the evidence proves, or throws. */
export function authorizePromotion(
  evidence: VerificationEvidence,
  { candidate, manifest_digest, trusted }: PromotionTerms,
): PromotionRoute {
  assertIntent(evidence, candidate, manifest_digest);
  if (evidence.tier3_result === "skipped") {
    assertExemption(evidence, trusted);

    return "exemption";
  }
  assert.equal(evidence.tier3_result, "success");
  assertCoverage(evidence.triage, trusted);
  assertLiveRun(evidence, candidate);

  return "live_run";
}
