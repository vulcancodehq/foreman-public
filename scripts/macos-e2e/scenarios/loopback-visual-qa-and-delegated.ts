import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { matching, rows, text } from "../../packaging/json-fields.ts";
import { sha256 } from "../../packaging/reviewed-notices.ts";
import { EVIDENCE_REPO, FIXTURE_REPO } from "../lib/fixture.ts";
import {
  countAssertions,
  type Check,
  type NestedResult,
} from "../lib/summary.ts";
import {
  DASHBOARD_PAGE,
  DASHBOARD_SCENARIO,
  PR_CHECK,
  TARGETS,
  REQUIRED_CHECKS,
} from "../loopback/fixture-repository.ts";
import { appActorOf } from "../loopback/identities.ts";
import { fileIssue, type FiledIssue } from "../loopback/lane-steps.ts";
import type { Pull } from "../loopback/model.ts";
import {
  abandon,
  openOutsidePull,
  statusQa,
  checkDelivered,
  reviewedWebhooks,
} from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";
import { delegatedAcceptance } from "./delegated-acceptance.ts";
import {
  GATE,
  classified,
  passedCheck,
  CLASSIFICATION,
} from "../loopback/check-evidence.ts";
import { cancelInFlight } from "../loopback/slow-diagnostic.ts";
import {
  checkRefineReader,
  reviewMirrored,
} from "./loopback-refine-bridge-prune.ts";
import {
  checkAssessedAfterReview,
  checkReusedPass,
  rejectThenApprove,
} from "./loopback-visual-qa-v2.ts";
import { checkTelemetry, checkVisualRecords } from "./observability.ts";

const MILESTONE = "v3";
const [REVIEW = ""] = REQUIRED_CHECKS;

async function checkNonUi(
  stage: Stage,
  check: Check,
  pull: Pull,
): Promise<void> {
  await classified(stage, pull, { base: pull.baseSha, as: "non-ui" });
  const { qa } = await statusQa(stage, pull);
  check(
    "non-ui: Pair needs no Visual QA for a change outside the UI",
    isRecord(qa) && qa.required === false && qa.state === "not_required",
    qa,
  );
}

async function checkEvidence(
  stage: Stage,
  check: Check,
  pull: Pull,
): Promise<void> {
  const { number, headSha, baseSha } = pull;
  const gate = await passedCheck(stage, headSha, GATE);
  check(
    "ui: the QA App passes the exact head of the pull request",
    gate.actor === appActorOf("qa") &&
      gate.externalId === `pair-qa-gate:v1:${String(number)}:${headSha}`,
    gate,
  );
  const run = await stage.qaRun(number, headSha);
  const result = jsonRecord(JSON.parse(text(run, "result_json")));
  const screenshot = matching(
    run,
    "actual_screenshot_sha256",
    /^[0-9a-f]{64}$/,
  );
  check(
    "ui: foreman-qad stored a real replay that the vision backend judged",
    result.vision_invoked === true && run.base_sha === baseSha,
    run,
  );

  const commit = matching(run, "evidence_commit", /^[0-9a-f]{40}$/);
  const files = JSON.parse(text(run, "evidence_files_json")) as unknown;
  const actual = rows({ files }, "files").find(({ path }) =>
    String(path).endsWith("/actual.png"),
  );
  const { git, isPrivate } = stage.github.evidence;
  const blob = await git.resolve(`${commit}:${String(actual?.path)}`, "object");
  const bytes = blob === null ? null : await git.blob(blob);
  check(
    `ui: ${EVIDENCE_REPO} holds the exact screenshot in private`,
    isPrivate &&
      blob === actual?.blob_sha &&
      bytes !== null &&
      sha256(bytes) === screenshot,
    { actual, blob },
  );
}

async function checkUi(stage: Stage, check: Check, pull: Pull): Promise<void> {
  const payload = await classified(stage, pull, {
    base: pull.baseSha,
    as: "ui",
  });
  const premature = await stage.qaAssessments(pull.number, pull.headSha);
  check(
    "ui: Visual QA assesses nothing while the approval is withheld",
    premature.length === 0,
    premature,
  );
  const verdict = await reviewMirrored(stage, check, pull);
  check(
    "ui: the control App names the dashboard scenario as an obligation",
    verdict === "approve" &&
      rows(payload, "obligations").some(
        ({ scenario }) => scenario === DASHBOARD_SCENARIO,
      ),
    payload,
  );
  await checkEvidence(stage, check, pull);
  await checkAssessedAfterReview(stage, check, pull);
  await checkDelivered(stage, check, [
    "ui",
    reviewedWebhooks(pull, [REVIEW, CLASSIFICATION, GATE]),
  ]);
  const configured = await passedCheck(stage, pull.headSha, PR_CHECK);
  check(
    "ui: the control App publishes the isolated pull request check",
    configured.actor === appActorOf("control"),
    configured,
  );
  const bounded = await stage.foreman([
    "run-diagnostic",
    FIXTURE_REPO,
    "--ref",
    pull.headSha,
    "--timeout-ms",
    "20000",
    "--command",
    "/usr/bin/true",
  ]);
  check(
    "diagnostic: foreman run-diagnostic exits with 0",
    bounded.exit_code === 0 && bounded.timed_out !== true,
    bounded,
  );
}

async function cancelBeforeAdmission(
  stage: Stage,
  check: Check,
  { number, headSha, baseSha }: Pull,
): Promise<void> {
  const job = `foremand-pr-check-e2e-${String(number)}-early`;
  const cancelled = await stage.diagnose("diag.cancel", {
    job_id: job,
    reason: "Synthetic early cancellation",
  });
  const later = await stage.diagnose("diag.pr_check", {
    repo: FIXTURE_REPO,
    job_id: job,
    pr: number,
    commit_sha: headSha,
    configured: {
      config_commit: baseSha,
      commands: [["node", "app/test.mjs"]],
      setup: "none",
      budget_minutes: 30,
    },
  });
  check(
    "cancel: a check that is cancelled before admission never runs",
    cancelled.ok && !later.ok && later.code === "cancelled",
    { cancelled, later },
  );
}

async function checkPulls(stage: Stage, check: Check): Promise<void> {
  const file = (title: string, path: string): Promise<FiledIssue> =>
    fileIssue(stage, { title, milestone: MILESTONE, file: path });

  const nonUi = await openOutsidePull(
    stage,
    await file("Change a file outside the UI", TARGETS.disjoint),
    { branch: "outside/non-ui" },
  );
  const ui = await openOutsidePull(
    stage,
    await file("Change the dashboard", DASHBOARD_PAGE),
    { branch: "outside/dashboard" },
  );
  try {
    await checkNonUi(stage, check, nonUi);
    await checkUi(stage, check, ui);
    await checkVisualRecords(stage, check, ui);
    await cancelBeforeAdmission(stage, check, ui);
    await cancelInFlight(stage, check, ui);
    await checkReusedPass(stage, check, ui);
  } finally {
    for (const pull of [ui, nonUi]) await abandon(stage, pull);
  }
}

/** `nested` also receives the delegated-acceptance assertions, which the run summary reports. */
export async function visualQaAndDelegated(
  stage: Stage,
  check: Check,
  nested: NestedResult,
): Promise<void> {
  await checkRefineReader(stage, check);
  await checkPulls(stage, check);
  await rejectThenApprove(stage, check, MILESTONE);
  let capabilities: string[] = [];
  await countAssertions(nested, check, async (counted) => {
    capabilities = await delegatedAcceptance(stage, counted);
  });
  await checkTelemetry(stage, check, capabilities);
}
