import { isDeepStrictEqual } from "node:util";
import { isRecord } from "../../distribution/json.ts";
import {
  list,
  positiveInteger,
  rows,
  type Fields,
} from "../../packaging/json-fields.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { until } from "../lib/process.ts";
import type { Check } from "../lib/summary.ts";
import {
  ACCEPTANCE_FILES,
  REQUIRED_CHECKS,
} from "../loopback/fixture-repository.ts";
import { appActorOf } from "../loopback/identities.ts";
import {
  eventCursor,
  fileIssue,
  lanePull,
  launch,
  waitForEvent,
  waitForLane,
  waitForMain,
  withLane,
  type FiledIssue,
  settled,
} from "../loopback/lane-steps.ts";
import type { Pull } from "../loopback/model.ts";
import {
  abandon,
  finishCi,
  merged,
  openOutsidePull,
  reviewPull,
  statusQa,
  checkDelivered,
  reviewedWebhooks,
} from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";
import {
  CLASSIFICATION,
  GATE,
  checkNamed,
  checkPayload,
  neverCovered,
  passedCheck,
} from "../loopback/check-evidence.ts";
import { checkDesignLog, laneCapability } from "./observability.ts";

const MILESTONE = "v3";
const [REVIEW = ""] = REQUIRED_CHECKS;
const GRANT = `role:${FIXTURE_REPO}`;

async function isInactive(stage: Stage): Promise<boolean> {
  const shown = await stage.foreman(["authority", "show", FIXTURE_REPO]);

  return ["roles", "grants"].every((key) => list(shown, key).length === 0);
}

async function refuseUncovered(stage: Stage, check: Check): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Change an acceptance without authority",
    milestone: MILESTONE,
    file: ACCEPTANCE_FILES.change,
  });
  const pull = await openOutsidePull(stage, issue, {
    branch: "outside/uncovered",
  });
  const { headSha } = pull;
  const verdict = await reviewPull(stage, pull);
  const gate = await settled("Visual QA to refuse the uncovered change", () => {
    const run = checkNamed(stage, headSha, GATE);

    return run?.status === "completed" && run;
  });
  const payload = checkPayload(
    checkNamed(stage, headSha, CLASSIFICATION),
    "classification",
  );
  check(
    "uncovered: only the missing authority withholds the delegation",
    verdict === "approve" &&
      payload?.classification === "unknown" &&
      list(payload, "reasons").includes(
        `acceptance_only: acceptance-change authority does not cover issue #${String(issue.number)}`,
      ),
    payload,
  );
  check(
    "uncovered: Visual QA requires an action for the unknown classification",
    gate.conclusion === "action_required" &&
      isDeepStrictEqual(checkPayload(gate, "gate")?.reasons, [
        "visual_classification_unknown",
      ]),
    gate,
  );
  await checkDelivered(stage, check, [
    "uncovered",
    reviewedWebhooks(pull, [REVIEW, CLASSIFICATION, GATE]),
  ]);
  await abandon(stage, pull);
  const history = stage.github.product.checks.history(headSha);
  check(
    "uncovered: no publication for the head ever passed or carried a delegation",
    neverCovered(history),
    history,
  );
}

async function fileDesign(stage: Stage, check: Check) {
  const product = await fileIssue(stage, {
    title: "Show the approved settings screen",
    milestone: MILESTONE,
    file: ACCEPTANCE_FILES.design,
  });
  const design = await fileIssue(stage, {
    title: "Approve the settings screen",
    milestone: MILESTONE,
    file: ACCEPTANCE_FILES.design,
    designFor: product.number,
  });
  const target = ["design", FIXTURE_REPO, String(product.number)];
  await until("foremand to match the design issue", async (timeoutMs) => {
    const report = await stage
      .foreman(target, {
        allowFailure: true,
        timeoutMs,
      })
      .catch(() => null);

    return (
      report?.eligible === true &&
      rows(report, "design_issues").some(
        ({ number, trusted }) => number === design.number && trusted === true,
      )
    );
  });
  const { action } = await stage.foreman([...target, "--file"]);
  check(
    "design: foreman design links the design issue to its product issue",
    action === "relation-added" &&
      stage.github.product.issues
        .get(product.number)
        .blockedBy.includes(design.number),
    action,
  );

  return { design, product };
}

interface Covered {
  label: "design" | "acceptance";
  issue: FiledIssue;
  /** What the decision is about: the product issue of a design, or the issue itself. */
  subject: number;
  action: "design-approval" | "acceptance-change";
  revision: number;
}

/** Checks the classification of a covered head and returns its delegation. */
function checkClassification(
  stage: Stage,
  check: Check,
  { label, revision, pull }: Covered & { pull: Pull },
): Fields {
  const payload =
    checkPayload(
      checkNamed(stage, pull.headSha, CLASSIFICATION),
      "classification",
    ) ?? {};
  const delegation = isRecord(payload.delegation) ? payload.delegation : {};
  check(
    `${label}: the control App delegates the head to the autonomous role`,
    payload.classification === "unknown" &&
      payload.head_sha === pull.headSha &&
      delegation.grant === GRANT &&
      delegation.revision === revision,
    payload,
  );

  return delegation;
}

async function checkDelegation(
  stage: Stage,
  check: Check,
  covered: Covered & { pull: Pull },
): Promise<void> {
  const { label, subject, action, pull } = covered;
  const gate = await passedCheck(stage, pull.headSha, GATE);
  const delegation = checkClassification(stage, check, covered);
  check(
    `${label}: Visual QA passes the head only as a delegated acceptance`,
    gate.actor === appActorOf("qa") &&
      isDeepStrictEqual(checkPayload(gate, "gate")?.reasons, [
        "delegated_acceptance_only",
      ]),
    gate,
  );
  const decision = await stage.foreman([
    "authority",
    "check",
    FIXTURE_REPO,
    "--action",
    action,
    "--subject",
    String(subject),
  ]);
  check(
    `${label}: the ${action} decision covers its own subject`,
    decision.decision === "allow" &&
      decision.grant_id === GRANT &&
      decision.decision_id === delegation.decision_id,
    decision,
  );
  const { qa } = await statusQa(stage, pull);
  check(
    `${label}: pair status-qa reports a delegated approval`,
    isRecord(qa) && qa.state === "approved" && qa.verdict === "delegated",
    qa,
  );
}

/** Lands or abandons the covered change, and returns the capability of its lane. */
async function landCovered(
  stage: Stage,
  check: Check,
  covered: Covered,
): Promise<string> {
  const { label, issue } = covered;
  const cursor = await eventCursor(stage);
  const lane = await launch(stage, issue, { after: "review" });

  return withLane(stage, lane, async () => {
    const pull = await lanePull(stage, lane);
    const capability = await laneCapability(stage, lane);
    await checkDelegation(stage, check, { ...covered, pull });
    await waitForEvent(
      stage,
      [cursor, "lane_parked_armed"],
      (event) =>
        event.attempt_id === lane.attemptId && event.pr_number === pull.number,
    );
    check(
      `${label}: foremand arms squash auto-merge on the delegated head`,
      pull.autoMerge?.enabledBy === appActorOf("control"),
      pull.autoMerge,
    );
    await checkDelivered(stage, check, [
      label,
      reviewedWebhooks(pull, [REVIEW, CLASSIFICATION, GATE]),
    ]);
    if (label === "design") {
      await checkDesignLog(stage, check, {
        attemptId: lane.attemptId,
        secrets: [capability],
      });
      await abandon(stage, pull);
      await waitForLane(stage, lane, "retired");

      return capability;
    }
    const delegated = pull.headSha;
    await finishCi(stage, delegated);
    await waitForMain(stage, await merged(pull));
    await waitForLane(stage, lane, "merged");
    check(
      `${label}: the delegated head merges`,
      pull.mergedAt !== null && pull.headSha === delegated,
      pull,
    );

    return capability;
  });
}

/** Runs `work` with the role, and always proves that no authority is left behind. */
async function withAutonomousRole(
  stage: Stage,
  check: Check,
  work: (revision: number) => Promise<void>,
): Promise<void> {
  const role = ["authority", "role"];
  try {
    const set = await stage.foreman([
      ...role,
      "set",
      FIXTURE_REPO,
      "autonomous",
    ]);
    await work(positiveInteger(set, "revision"));
  } finally {
    await stage
      .foreman([...role, "clear", FIXTURE_REPO], { allowFailure: true })
      .catch(() => null);
  }
  check(
    "authority: clearing the role leaves no role and no grant",
    await isInactive(stage),
  );
}

/** Returns the capabilities of the lanes that it ran, which no record may hold. */
export async function delegatedAcceptance(
  stage: Stage,
  check: Check,
): Promise<string[]> {
  check(
    "authority: no role or grant is active before the delegation",
    await isInactive(stage),
  );
  await refuseUncovered(stage, check);
  const { design, product } = await fileDesign(stage, check);
  const change = await fileIssue(stage, {
    title: "Change an acceptance with authority",
    milestone: MILESTONE,
    file: ACCEPTANCE_FILES.change,
  });
  const capabilities: string[] = [];
  await withAutonomousRole(stage, check, async (revision) => {
    const designer = await landCovered(stage, check, {
      label: "design",
      issue: design,
      subject: product.number,
      action: "design-approval",
      revision,
    });
    const implementer = await landCovered(stage, check, {
      label: "acceptance",
      issue: change,
      subject: change.number,
      action: "acceptance-change",
      revision,
    });
    capabilities.push(designer, implementer);
  });

  return capabilities;
}
