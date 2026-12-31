import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { rows, text } from "../../packaging/json-fields.ts";
import {
  LIVE_CASES,
  NOT_OWNED_CASES,
  OWNED_CASES,
  REVOKED_CASES,
  type Target,
} from "../drivers/isolation-probes.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { until } from "../lib/process.ts";
import { checkProbes } from "../lib/probes.ts";
import type { Check } from "../lib/summary.ts";
import { CI_CHECK, TARGETS, PR_CHECK } from "../loopback/fixture-repository.ts";
import { appActorOf } from "../loopback/identities.ts";
import type { Stage } from "../loopback/stage.ts";
import {
  dropIssue,
  eventCursor,
  fileIssue,
  lanePull,
  laneRecord,
  launch,
  noticeOpen,
  planOf,
  resumeForCheck,
  setHold,
  waitForEvent,
  waitForLane,
  waitForMain,
  withLane,
  type FiledIssue,
  type LaunchedLane,
  LONG_WAIT_MS,
} from "../loopback/lane-steps.ts";
import {
  armed,
  failParkedCheck,
  finishCi,
  isArmed,
  merged,
  rearmReviewed,
  reviewPull,
  checkDelivered,
  reviewedWebhooks,
} from "../loopback/pull-steps.ts";
import type { Pull } from "../loopback/model.ts";
import { passedCheck } from "../loopback/check-evidence.ts";
import {
  HOST_SETTINGS,
  failOverWhileExhausted,
  checkNativeRoute,
  checkNewConversation,
} from "./loopback-host-config.ts";
import { checkArmedRecords, laneCapability } from "./observability.ts";

const MILESTONE = "v1";
const REVIEW = "Pair review";

interface ArmedLane {
  issue: FiledIssue;
  lane: LaunchedLane;
  pull: Pull;
  cursor: number;
  noticeId: unknown;
}

async function openNotice(stage: Stage, check: Check, pull: Pull) {
  const { notice } = await stage.foreman([
    "notify",
    FIXTURE_REPO,
    "--kind",
    "info",
    "--pr",
    String(pull.number),
    "--message",
    "Synthetic notice that waits for the merge",
  ]);
  const id = isRecord(notice) ? notice.notice_id : undefined;
  check(
    "armed: the fixture notice is open before the merge",
    id !== undefined && (await noticeOpen(stage, id)),
    notice,
  );

  return id;
}

/** Every status that the fake GitHub announced for one check run, in order. */
const announcedStatuses = ({ github }: Stage, id: number) =>
  github.events.flatMap(({ fields: { check_run: run } }) =>
    isRecord(run) && run.id === id ? [run.status] : [],
  );

async function checkParked(
  stage: Stage,
  check: Check,
  { lane, pull, cursor, capability }: ArmedLane & { capability: string },
): Promise<void> {
  const parked = await waitForEvent(
    stage,
    [cursor, "lane_parked_armed"],
    (event) =>
      event.attempt_id === lane.attemptId && event.pr_number === pull.number,
  );
  const review = await passedCheck(stage, pull.headSha, REVIEW);
  const statuses = announcedStatuses(stage, review.id);
  check(
    "armed: the reviewer published one check in progress and then completed it",
    review.actor === appActorOf("reviewer") &&
      statuses[0] === "in_progress" &&
      statuses.at(-1) === "completed",
    statuses,
  );
  check(
    "armed: foremand armed squash auto-merge while the CI check was missing",
    isArmed(stage, pull),
    { parked, armed: pull.autoMerge },
  );
  checkProbes(check, "armed: the parked lane", {
    reported: await stage.settledRevocation(lane.account, capability),
    cases: REVOKED_CASES,
  });
}

async function checkReclaimed(
  stage: Stage,
  check: Check,
  [phase, { workspace }]: readonly [string, LaunchedLane],
): Promise<void> {
  await stage.foreman(["verify", FIXTURE_REPO]);
  const reclaimed = await until(
    "the merged workspace to disappear",
    async () => !(await stage.exists(workspace)),
  ).catch(() => false);
  check(`${phase}: foreman verify reclaims the workspace`, reclaimed);
}

async function checkMerged(
  stage: Stage,
  check: Check,
  { issue, lane, pull, cursor, noticeId }: ArmedLane,
): Promise<void> {
  const { git } = stage.github.product;
  const mergeSha = await merged(pull);
  await waitForEvent(
    stage,
    [cursor, "pr_merged"],
    (event) => event.pr_number === pull.number && event.merge_sha === mergeSha,
  );
  await waitForLane(stage, lane, "merged");
  await checkDelivered(stage, check, [
    "merged",
    [
      ...reviewedWebhooks(pull, [REVIEW]),
      { event: "pull_request", action: "closed", subject: pull.number },
    ],
  ]);
  check(
    "merged: the fake GitHub squashed the reviewed head onto main",
    (await git.parents(mergeSha)).join() === issue.base &&
      (await git.treeOf(mergeSha)) === (await git.treeOf(pull.headSha)),
    mergeSha,
  );
  const acknowledged = await until(
    "the merge to acknowledge the notice",
    async () => !(await noticeOpen(stage, noticeId)),
  ).catch(() => false);
  check("merged: the merge acknowledged the notice", acknowledged);
  await waitForMain(stage, mergeSha);
  await checkReclaimed(stage, check, ["merged", lane]);
}

async function armAndMerge(stage: Stage, check: Check): Promise<void> {
  const { product } = stage.github;
  const issue = await fileIssue(stage, {
    title: "Arm an approved pull request while its CI is pending",
    milestone: MILESTONE,
    file: TARGETS.armed,
  });
  const cursor = await eventCursor(stage);
  const lane = await launch(stage, issue, { after: "review" });
  await withLane(stage, lane, async () => {
    const pull = await lanePull(stage, lane);
    check(
      "armed: the relay published the commit and the pull request as the lane App",
      pull.author === appActorOf("lanes") &&
        pull.headSha === (await product.branch(lane.plan.branch)),
      pull,
    );
    const noticeId = await openNotice(stage, check, pull);
    const armed = { issue, lane, pull, cursor, noticeId };
    const capability = await laneCapability(stage, lane);
    await checkParked(stage, check, { ...armed, capability });
    const secrets = [capability];
    await checkArmedRecords(stage, check, { lane, pull, secrets });
    await finishCi(stage, pull.headSha);
    await checkMerged(stage, check, armed);
  });
}

async function repairFailedCheck(stage: Stage, check: Check): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Repair an armed pull request whose CI fails",
    milestone: MILESTONE,
    file: TARGETS.armed,
  });
  const lane = await launch(stage, issue, { after: "review", pinned: false });
  await withLane(stage, lane, async () => {
    await checkNativeRoute(stage, check, lane);
    const pull = await lanePull(stage, lane);
    await waitForLane(stage, lane, "parked_armed");
    const { number, headSha: head, baseSha: base } = pull;
    check("repair: the lane parks before its CI ends", isArmed(stage, pull));
    const noticeId = await failParkedCheck(stage, check, { lane, pull });
    const repairs = { pull: number, head, base, check: CI_CHECK };
    const report = await resumeForCheck(stage, lane, repairs);
    check(
      "repair: foreman resume wakes the same parked attempt",
      report.attempt_id === lane.attemptId &&
        report.reason === "check_failed" &&
        report.previous_state === "parked_armed" &&
        report.new_state === "running",
      report,
    );
    await checkNewConversation(stage, check, lane);
    await waitForLane(stage, lane, "parked_armed");
    const review = await passedCheck(stage, pull.headSha, REVIEW);
    check(
      "repair: the reviewed fix is a new head that foremand parks as armed",
      pull.headSha !== head &&
        review.actor === appActorOf("reviewer") &&
        isArmed(stage, pull),
      pull,
    );
    await finishCi(stage, pull.headSha);
    await waitForMain(stage, await merged(pull));
    await waitForLane(stage, lane, "merged");
    check(
      "repair: the merge acknowledges the wake notice",
      !(await noticeOpen(stage, noticeId)),
    );
    await checkReclaimed(stage, check, ["repair", lane]);
  });
}

/** Runs `work` beside a lane of another issue and account, which only holds its capability. */
async function besideIdleLane(
  stage: Stage,
  check: Check,
  work: (capability: string) => Promise<void>,
): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Hold a capability beside another lane",
    milestone: MILESTONE,
    file: TARGETS.review,
  });
  const lane = await launch(stage, issue, { after: "idle", account: "routed" });
  const presented = await withLane(stage, lane, async () => {
    const capability = await laneCapability(stage, lane, "live");
    checkProbes(check, "isolation: the other lane's capability", {
      reported: jsonRecord(await stage.marker(lane, "live")),
      cases: LIVE_CASES,
    });
    await work(capability);

    return capability;
  });
  await waitForLane(stage, lane, "exited");
  checkProbes(check, "isolation: the other lane after its stop", {
    reported: await stage.settledRevocation(lane.account, presented),
    cases: REVOKED_CASES,
  });
  await dropIssue(stage, issue);
}

/** A lane's capability reaches the pull request and job of its own issue, and no others. */
async function checkOwnership(
  stage: Stage,
  check: Check,
  { lane, pull }: Pick<ArmedLane, "lane" | "pull">,
): Promise<void> {
  const selector = `pr:${String(pull.number)}`;
  const { job } = await stage.foreman([
    "logs",
    "review",
    selector,
    "--repo",
    FIXTURE_REPO,
  ]);
  const target = JSON.stringify({
    repo: FIXTURE_REPO,
    pr: pull.number,
    head: pull.headSha,
    base: pull.baseSha,
    job: text(jsonRecord(job), "job_id"),
  } satisfies Target);
  const own = await laneCapability(stage, lane);

  const checkOwn = async (phase: string) => {
    checkProbes(check, `isolation: the owning lane ${phase}`, {
      reported: await stage.probe(lane.account, ["owned", target], own),
      cases: OWNED_CASES,
    });
  };

  await checkOwn("before the refusals");
  await besideIdleLane(stage, check, async (capability) => {
    checkProbes(check, "isolation: a lane of another issue", {
      reported: await stage.probe("routed", ["not-owned", target], capability),
      cases: NOT_OWNED_CASES,
    });
  });
  await checkOwn("after the refusals");
}

async function mergeAlreadyClean(stage: Stage, check: Check): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Merge a pull request that is already clean",
    milestone: MILESTONE,
    file: TARGETS.clean,
  });
  const lane = await launch(stage, issue, { after: "hold" });
  await withLane(stage, lane, async () => {
    const pull = await lanePull(stage, lane);
    await setHold(stage, issue, true);
    const verdict = await reviewPull(stage, pull);
    await finishCi(stage, pull.headSha);
    await passedCheck(stage, pull.headSha, PR_CHECK);
    const status = await until(
      "the held pull request to be clean",
      async () => {
        const state = await stage.github.product.pulls.mergeState(pull);

        return state.status === "CLEAN" && state.status;
      },
      { timeoutMs: LONG_WAIT_MS },
    );
    check(
      "clean: the held pull request is approved, clean and not armed",
      verdict === "approve" && pull.autoMerge === null,
      { verdict, status },
    );
    await checkOwnership(stage, check, { lane, pull });
    await setHold(stage, issue, false);
    const reviewed = pull.headSha;
    const report = await rearmReviewed(stage, pull);
    await merged(pull);
    check(
      "clean: rearm merged the reviewed head without arming auto-merge",
      pull.headSha === reviewed &&
        pull.armingEvents.length === 0 &&
        rows(report, "results").some(
          ({ pr, reason }) =>
            pr === pull.number && reason === "merged already-clean PR",
        ),
      report,
    );
  });
}

async function mergeRouted(stage: Stage, check: Check): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Merge the change of a routed lane",
    milestone: MILESTONE,
    file: TARGETS.routed,
  });
  const lane = await launch(stage, issue, {
    after: "review",
    account: "routed",
  });
  await withLane(stage, lane, async () => {
    const record = await laneRecord(stage, lane);
    check(
      "routed: the lane runs on the routed account and its own route",
      record.account === "routed" && record.route === "e2e-routed",
      record,
    );
    const pull = await lanePull(stage, lane);
    await armed(pull);
    await finishCi(stage, pull.headSha);
    await waitForMain(stage, await merged(pull));
    await waitForLane(stage, lane, "merged");
    check("routed: the pull request merged", pull.mergedAt !== null);
  });
}

async function checkGoalClosed(stage: Stage, check: Check): Promise<void> {
  const plan = await until(
    "the milestone goal to complete",
    async (timeoutMs) => {
      const goalScope = { milestone: MILESTONE };
      const current = await planOf(stage, goalScope, timeoutMs);
      const goal = current?.goal;

      return isRecord(goal) && goal.outcome === "completed" && current;
    },
  ).catch(() => null);
  check(
    "goal: the plan of the closed milestone has no ready or running work",
    plan !== null &&
      ["ready", "running"].every(
        (key) => plan[key] === undefined || rows(plan, key).length === 0,
      ),
    plan,
  );
}

export async function lifecycleAndArm(
  stage: Stage,
  check: Check,
): Promise<void> {
  await armAndMerge(stage, check);
  await stage.withForemand(HOST_SETTINGS, async () => {
    await failOverWhileExhausted(stage, check, MILESTONE);
    await repairFailedCheck(stage, check);
  });
  await mergeAlreadyClean(stage, check);
  await mergeRouted(stage, check);
  await checkGoalClosed(stage, check);
}
