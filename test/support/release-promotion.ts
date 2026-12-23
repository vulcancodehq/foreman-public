import assert from "node:assert/strict";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { MirrorRuntime } from "../../scripts/mirror-ci-lib.ts";
import {
  promoteRelease,
  type PromotionOptions,
  type PromotionRequest,
} from "../../scripts/packaging/promote-release.ts";
import type { TrustedImpact } from "../../scripts/packaging/promotion-gate.ts";
import { computeManifestDigest } from "../../scripts/packaging/promotion-record.ts";
import {
  parseCandidatePublication,
  type CandidatePublicationRecord,
  type ReleaseAssetRecord,
} from "../../scripts/packaging/release-records.ts";
import { releaseStateStore } from "../../scripts/packaging/release-state.ts";
import {
  takeSandboxClient,
  type VerificationEvidence,
} from "../../scripts/packaging/sandbox-evidence.ts";
import { sha256, type HostFaults } from "./release-host.ts";
import {
  addBaseline,
  at,
  releaseTag,
  requestIds,
  type Lab,
  type Publication,
} from "./release-publication.ts";
import { exec } from "./release-repo.ts";
import { zipArchive, type ZipEntry } from "./zip.ts";

const sandboxPath = "repos/vulcancodehq/foreman-sandbox/actions/";
const bot = { id: 333349492, type: "Bot" };
const headSha = "a".repeat(40);
const runTag = "e2e-run-1-abc";
export const sandboxRunId = 123456;
export const artifactId = 555555;
export const allSuites = [
  "upgrade-doctor",
  "negative-security-isolation",
  "launch-stop-reclaim",
  "lifecycle-clean-and-arm",
  "webhook-races-and-conflicts",
  "visual-qa-and-pr-check",
  "restart-and-catchup",
];
/** The suites a default live run selects, which leaves room to add or drop one. */
export const someSuites = ["upgrade-doctor", "visual-qa-and-pr-check"];

export const promoter = {
  workflow: ".github/workflows/promote-release.yml",
  run_id: 111222,
  run_attempt: 1,
  ref: "refs/heads/main" as const,
  sha: "e".repeat(40),
};

const testedArchives = (assets: ReleaseAssetRecord[]) =>
  assets.filter(({ name }) => /apple-darwin|distribution/.test(name));

const job = (name: string, conclusion = "success") => ({
  name,
  status: "completed",
  conclusion,
});

function liveReceipts(
  candidate: CandidatePublicationRecord,
  suites: string[],
): Pick<VerificationEvidence, "execution" | "cleanup"> {
  const { version, request_id, assets, baseline_transition } = candidate;
  const binding = { sandbox_run_id: sandboxRunId, sandbox_run_attempt: 1 };

  return {
    execution: {
      run_id: runTag,
      ok: true,
      manifest_digest: computeManifestDigest(candidate),
      request_id,
      ...binding,
      observed_candidate_version: version,
      observed_previous_version: suites.includes("upgrade-doctor")
        ? (baseline_transition.tag?.slice(1) ?? null)
        : null,
      downloaded_assets: {
        candidate: testedArchives(structuredClone(assets)),
        previous: testedArchives(structuredClone(baseline_transition.assets)),
      },
      suites: suites.map((id) => ({
        id,
        status: "passed",
        assertion_count: 3,
        failed_count: 0,
      })),
      delegated_acceptance: suites.includes("visual-qa-and-pr-check")
        ? { ok: true, assertion_count: 12, failed_count: 0 }
        : null,
    },
    cleanup: { schema_version: 1, ok: true, run_tag: runTag, ...binding },
  };
}

function sandboxEvidence(
  candidate: CandidatePublicationRecord,
  suites: string[],
): VerificationEvidence {
  const releases = {
    candidate_release: candidate.tag,
    previous_release: candidate.baseline_transition.tag,
  };
  const exempt = !suites.length;

  return {
    schema_version: 1,
    repository: "vulcancodehq/foreman-sandbox",
    repository_id: 1504428812,
    workflow: ".github/workflows/verify-candidate.yml",
    sandbox_run_id: sandboxRunId,
    sandbox_run_attempt: 1,
    sandbox_head_sha: headSha,
    run_tag: runTag,
    event_name: "repository_dispatch",
    event_action: "verify-candidate",
    sender: { ...bot },
    actor_id: bot.id,
    triggering_actor_id: bot.id,
    promote: true,
    simulate_failure: false,
    cancelled: false,
    ...releases,
    request_id: candidate.request_id,
    manifest_digest: computeManifestDigest(candidate),
    triage_result: "success",
    tier3_result: exempt ? "skipped" : "success",
    triage: {
      ...releases,
      evaluator_ref: "refs/heads/main",
      evaluator_commit_sha: "b".repeat(40),
      floor_source: "impact_map",
      floor_suites: [...suites],
      selected_suites: [...suites],
      unmapped_files: [],
      ignored_release_metadata: ["Cargo.toml"],
      override: "auto",
      skip_e2e: exempt,
      skip_upgrade: false,
      needs_playwright: suites.includes("visual-qa-and-pr-check"),
    },
    ...(exempt
      ? { execution: null, cleanup: null }
      : liveReceipts(candidate, suites)),
  };
}

/** Everything the promoter reads outside this repository. Rows change one part of it. */
export function sandboxScenario(
  candidate: CandidatePublicationRecord,
  suites: string[],
) {
  const evidence = sandboxEvidence(candidate, suites);
  const impact: TrustedImpact = {
    suites: allSuites,
    floor_suites: [...suites],
    unmapped_files: [],
  };

  return {
    evidence,
    impact,
    receipts: (executed: string[]) => liveReceipts(candidate, executed),
    run: {
      id: sandboxRunId,
      repository: { id: 1504428812, full_name: "vulcancodehq/foreman-sandbox" },
      path: ".github/workflows/verify-candidate.yml",
      head_branch: "main",
      head_sha: headSha,
      event: "repository_dispatch",
      run_attempt: 1,
      status: "completed",
      conclusion: "success",
      actor: { ...bot, login: "vulcan-release[bot]" },
      triggering_actor: { ...bot, login: "vulcan-release[bot]" },
    },
    jobs: [
      job("triage"),
      job("tier-3", evidence.tier3_result),
      job("evidence"),
      job("alert-hold", "skipped"),
    ],
    artifact: {
      id: artifactId,
      name: "verification-evidence",
      expired: false,
      workflow_run: { id: sandboxRunId, head_sha: headSha },
    },
    artifacts: 1,
    omitted: 0,
    digest: undefined as string | null | undefined,
    entries: [] as ZipEntry[],
    linked: false,
    /** Runs when the promoter downloads the evidence, after its first state read. */
    downloading: () => {},
    slept: (_total: number) => {},
    clock: { elapsed: 0, observationMs: 0 },
    readMs: 0,
    readTimeouts: [] as number[],
  };
}

export type Scenario = ReturnType<typeof sandboxScenario>;

export const sandboxToken = "fixture-sandbox-token";

function sandboxResponses(scenario: Scenario, zip: Buffer) {
  const { run, jobs, artifact, artifacts, omitted } = scenario;
  const digest =
    scenario.digest === undefined ? `sha256:${sha256(zip)}` : scenario.digest;
  const runPath = `runs/${sandboxRunId}`;

  return new Map<string, () => unknown>([
    [runPath, () => run],
    [
      `${runPath}/attempts/1/jobs?per_page=100`,
      () => ({ total_count: jobs.length + omitted, jobs }),
    ],
    [
      `${runPath}/artifacts?per_page=100`,
      () => ({
        total_count: artifacts,
        artifacts: Array.from({ length: artifacts }, () => ({
          ...artifact,
          digest,
        })),
      }),
    ],
  ]);
}

/** A sandbox reachable only through read-only `gh api` calls that carry its own token. */
export function sandboxRuntime(scenario: Scenario): MirrorRuntime {
  const content = JSON.stringify(scenario.evidence);
  const zip = zipArchive([
    {
      name: "evidence.json",
      content,
      mode: scenario.linked ? 0o120777 : 0o100644,
    },
    ...scenario.entries,
  ]);
  const responses = sandboxResponses(scenario, zip);
  const { clock } = scenario;

  return {
    now: () => (clock.elapsed += clock.observationMs),
    async sleep(ms) {
      clock.elapsed += ms;
      scenario.slept(clock.elapsed);
    },
    log: () => {},
    warn: () => {},
    run({ file, args, env, stdoutFile, timeoutMs }) {
      const [verb, path = "", ...others] = args;
      assert.deepEqual([file, verb, others], ["gh", "api", []]);
      assert.equal(env?.GH_TOKEN, sandboxToken);
      assert.ok(path.startsWith(sandboxPath), path);
      const resource = path.slice(sandboxPath.length);
      clock.elapsed += scenario.readMs;
      if (timeoutMs !== undefined) scenario.readTimeouts.push(timeoutMs);
      if (stdoutFile && resource === `artifacts/${artifactId}/zip`) {
        scenario.downloading();
        writeFileSync(stdoutFile, zip);

        return { status: 0, stdout: "" };
      }
      const response = responses.get(resource);

      return response
        ? { status: 0, stdout: JSON.stringify(response()) }
        : { status: 1, stdout: "", stderr: "gh: Not Found (HTTP 404)" };
    },
  };
}

/** A held, immutable candidate over an older `latest`, ready to be promoted. */
export function heldRelease(
  lab: Lab,
  faults: HostFaults = {},
  prepare: (publication: Publication) => void = addBaseline,
) {
  faults.edited = (release) => {
    release.immutable = true;
  };
  const publication = lab.setup(faults);
  prepare(publication);
  publication.publish();
  const { host, cmd, clock } = publication;
  const evaluator = lab.f.git("rev-parse", "main");
  host.log.length = 0;

  const promote = (
    scenario: Scenario,
    request: Partial<PromotionRequest> = {},
    options: Partial<PromotionOptions> = {},
  ) =>
    promoteRelease({
      request: {
        tag: releaseTag,
        request_id: requestIds[0] ?? "",
        sandbox_run_id: sandboxRunId,
        sandbox_run_attempt: 1,
        ...request,
      },
      dryRun: false,
      promoter,
      cwd: lab.f.source,
      cmd,
      sandbox: takeSandboxClient(
        { SANDBOX_EVIDENCE_READ_TOKEN: sandboxToken },
        sandboxRuntime(scenario),
      ),
      store: releaseStateStore(host.command),
      impact: () => scenario.impact,
      now: () => at(clock.hour),
      ...options,
    });

  return {
    ...publication,
    promote,
    scenario(suites = someSuites) {
      const candidate = parseCandidatePublication(publication.candidate());
      const scenario = sandboxScenario(candidate, suites);
      scenario.evidence.triage.evaluator_commit_sha = evaluator;

      return scenario;
    },
  };
}

export type HeldRelease = ReturnType<typeof heldRelease>;

/** A checkout of `main` that can advance without moving the shared fixture. */
export function trustedCheckout({ f }: Lab) {
  const cwd = join(f.directory, "trusted-main");
  f.git("worktree", "add", "--detach", cwd, "main");

  const git = (...args: string[]) => exec(cwd, "git", ...args);

  const head = () => git("rev-parse", "HEAD");

  const commit = (path: string) => {
    mkdirSync(dirname(join(cwd, path)), { recursive: true });
    writeFileSync(join(cwd, path), head());
    git("add", "--", path);
    git("commit", "-qm", `Change ${path}`);

    return head();
  };

  return {
    cwd,
    head,
    commit,
    mergeBranch() {
      const main = head();
      const branch = commit("docs/branch.md");
      git("checkout", "-q", "--detach", main);
      commit("docs/main.md");
      git("merge", "-q", "--no-ff", "-m", "Merge branch", branch);

      return branch;
    },
    remove: () => f.git("worktree", "remove", "--force", cwd),
  };
}

export const unmappedScenario = (p: HeldRelease) => {
  const scenario = p.scenario(allSuites);
  scenario.impact.unmapped_files.push("Cargo.lock");
  scenario.evidence.triage.unmapped_files.push("Cargo.lock");

  return scenario;
};

export const addedSuitesScenario = (p: HeldRelease) => {
  const scenario = p.scenario();
  scenario.impact.floor_suites = [];
  scenario.evidence.triage.floor_suites = [];

  return scenario;
};
