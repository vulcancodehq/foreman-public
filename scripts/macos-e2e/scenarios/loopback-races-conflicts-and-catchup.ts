import { isRecord } from "../../distribution/json.ts";
import { list, positiveInteger } from "../../packaging/json-fields.ts";
import { sha256 } from "../../packaging/reviewed-notices.ts";
import { until } from "../lib/process.ts";
import type { Check } from "../lib/summary.ts";
import {
  LOOPBACK_CONTRACT,
  REQUIRED_CHECKS,
  TARGETS,
} from "../loopback/fixture-repository.ts";
import { MAINTAINER, appActorOf } from "../loopback/identities.ts";
import {
  eventCursor,
  fileIssue,
  lanePull,
  launch,
  planOf,
  resumeForConflict,
  waitForEvent,
  waitForLane,
  waitForMain,
  waitForReady,
  withLane,
  type FiledIssue,
  type LaunchedLane,
  settled,
} from "../loopback/lane-steps.ts";
import { DEFAULT_BRANCH, type Pull } from "../loopback/model.ts";
import {
  armed,
  abandon,
  finishCi,
  mergeOutside,
  mergePlan,
  merged,
  openOutsidePull,
  outsideBody,
  reviewPull,
  openedHead,
  checkDelivered,
  reviewedWebhooks,
} from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";
import { classified, passedCheck } from "../loopback/check-evidence.ts";

const MILESTONE = "v2";
const [REVIEW = ""] = REQUIRED_CHECKS;

/** Pair binds its merge decision to the declaration at the base commit. */
const DECLARATION = sha256(LOOPBACK_CONTRACT);

async function requestChangesOnce(stage: Stage, check: Check): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Address a requested change before the merge",
    milestone: MILESTONE,
    file: TARGETS.review,
  });
  const lane = await launch(stage, issue, {
    after: "review",
    requestChanges: true,
  });
  await withLane(stage, lane, async () => {
    const pull = await lanePull(stage, lane);
    const first = await openedHead(stage, pull);
    const approval = await settled("the second round to approve", () =>
      pull.reviews.find(({ state }) => state === "APPROVED"),
    );
    const refusal = pull.reviews.find(
      ({ state }) => state === "CHANGES_REQUESTED",
    );
    check(
      "review: the reviewer refused the first head and approved the pushed fix",
      refusal?.commitId === first &&
        approval.commitId === pull.headSha &&
        first !== pull.headSha &&
        approval.author === appActorOf("reviewer"),
      pull.reviews,
    );
    const { enabledBy } = await armed(pull);
    await finishCi(stage, pull.headSha);
    await waitForMain(stage, await merged(pull));
    await waitForLane(stage, lane, "merged");
    check(
      "review: foremand armed the approved head, which merged without a founder",
      enabledBy === appActorOf("control") && pull.mergedAt !== null,
      pull.armingEvents,
    );
    await checkDelivered(stage, check, [
      "review",
      reviewedWebhooks(pull, [REVIEW]),
    ]);
  });
}

interface Race {
  issue: FiledIssue;
  lane: LaunchedLane;
  original: Pull;
  competing: Pull;
  disjoint: { issue: FiledIssue; pull: Pull };
  cursor: number;
}

async function checkEvidence(
  stage: Stage,
  check: Check,
  { disjoint: { issue, pull } }: Race,
): Promise<void> {
  const { github } = stage;
  const target = { base: issue.base, identity: DECLARATION };
  const blocked = await mergePlan(stage, pull, target);
  check(
    "disjoint: Pair names the failed evidence of the current head",
    blocked.arm === false &&
      list(blocked, "reasons").some((reason) =>
        String(reason).includes("evidence result failed: node app/test.mjs"),
      ),
    blocked,
  );
  const body = outsideBody(issue, pull.headSha, "pass");
  await github.exclusively(() =>
    github.product.pulls.update(pull.number, { body }, MAINTAINER),
  );
  const allowed = await mergePlan(stage, pull, target);
  check(
    "disjoint: passing evidence clears the block on the same head",
    allowed.arm === true,
    allowed,
  );
}

async function checkDisjoint(
  stage: Stage,
  check: Check,
  { disjoint: { issue, pull }, main }: Race & { main: string },
): Promise<void> {
  const { github } = stage;
  const { git, pulls } = github.product;
  const compared = await git.compare(main, pull.headSha);
  const { mergeable } = await pulls.mergeState(pull);
  const plan = await mergePlan(stage, pull, {
    base: main,
    identity: DECLARATION,
  });
  check(
    "disjoint: the pull request stays mergeable on the advanced main",
    mergeable === "MERGEABLE" &&
      compared?.mergeBase === issue.base &&
      plan.arm === true,
    { mergeable, compared, plan },
  );

  const head = pull.headSha;
  check("disjoint: its stored base is stale", pull.baseSha === issue.base);
  await github.exclusively(async () => {
    const branch = `base/${String(pull.number)}`;
    await github.product.createBranch(branch, main, MAINTAINER);
    await pulls.update(pull.number, { base: branch }, MAINTAINER);
    await pulls.update(pull.number, { base: DEFAULT_BRANCH }, MAINTAINER);
  });
  await reviewPull(stage, pull, "rebase");
  const backfilled = await classified(stage, pull, {
    base: main,
    as: "non-ui",
  });
  check(
    "disjoint: foremand backfills the non-UI classification for the new base",
    pull.baseSha === main && backfilled.head_sha === head,
    backfilled,
  );
  await abandon(stage, pull);
}

async function checkConflictWake(
  stage: Stage,
  check: Check,
  { lane, original, cursor, main }: Race & { main: string },
): Promise<void> {
  const conflict = await waitForEvent(
    stage,
    [cursor, "pr_conflict_detected"],
    (event) => event.pr_number === original.number && event.base_sha === main,
  );
  check(
    "conflict: foremand detects the overlapping change after the merge",
    original.state === "open",
    conflict,
  );
  const { report, branch } = await resumeForConflict(stage, lane, {
    pull: original.number,
    main,
  });
  check(
    "conflict: foreman resume wakes the original lane",
    report.reason === "conflict" && report.new_state === "running",
    report,
  );
  const replacement = await lanePull(stage, lane, branch);
  await settled(
    "the lane to close the superseded pull request",
    () => original.state === "closed",
  );
  await passedCheck(stage, replacement.headSha, REVIEW);
  check(
    "conflict: the relay published a reviewed replacement and closed the original",
    original.mergedAt === null &&
      replacement.number !== original.number &&
      replacement.baseSha === main,
    replacement,
  );
  await finishCi(stage, replacement.headSha);
  if (replacement.mergedAt === null && replacement.autoMerge === null)
    await mergeOutside(stage, replacement);
  await waitForMain(stage, await merged(replacement));
  check("conflict: the replacement merged", replacement.mergedAt !== null);
}

async function openRace(stage: Stage): Promise<Race> {
  const file = (title: string, target: string) =>
    fileIssue(stage, { title, milestone: MILESTONE, file: target });

  const cursor = await eventCursor(stage);
  const issue = await file("Wake a lane on a conflict", TARGETS.conflict);
  const rival = await file("Land a competing change", TARGETS.conflict);
  const other = await file("Keep a disjoint change valid", TARGETS.disjoint);
  const lane = await launch(stage, issue, { after: "hand-back" });

  return {
    issue,
    lane,
    cursor,
    original: await lanePull(stage, lane),
    competing: await openOutsidePull(stage, rival, {
      branch: "outside/competing",
    }),
    disjoint: {
      issue: other,
      pull: await openOutsidePull(stage, other, {
        branch: "outside/disjoint",
        evidence: "fail",
      }),
    },
  };
}

async function handBack(
  stage: Stage,
  check: Check,
  { lane, original, cursor }: Race,
): Promise<void> {
  await until("foremand to link the lane's pull request", async (timeoutMs) => {
    const goal = { milestone: MILESTONE };
    const running = (await planOf(stage, goal, timeoutMs))?.running;

    return (
      Array.isArray(running) &&
      running.some(
        (entry) =>
          isRecord(entry) &&
          entry.issue === lane.issue &&
          entry.pr === original.number,
      )
    );
  });
  await stage.touch(lane.account, `${lane.workspace}/.foreman-e2e-release`);
  const exited = await waitForEvent(
    stage,
    [cursor, "lane_exited"],
    (event) => event.attempt_id === lane.attemptId,
  );
  await waitForLane(stage, lane, "exited");
  check(
    "conflict: the lane handed back its open pull request before main moved",
    exited.outcome === "hand_back" &&
      exited.pr === original.number &&
      original.state === "open",
    exited,
  );
}

async function resolveRace(stage: Stage, check: Check): Promise<void> {
  const race = await openRace(stage);
  await withLane(stage, race.lane, async () => {
    const { competing, disjoint } = race;
    await handBack(stage, check, race);
    await reviewPull(stage, competing);
    await reviewPull(stage, disjoint.pull);
    await classified(stage, disjoint.pull, {
      base: disjoint.issue.base,
      as: "non-ui",
    });
    await checkEvidence(stage, check, race);
    await finishCi(stage, competing.headSha);
    const main = await mergeOutside(stage, competing);
    await waitForMain(stage, main);
    const advanced = { ...race, main };
    await checkDisjoint(stage, check, advanced);
    await checkConflictWake(stage, check, advanced);
  });
}

async function deliveriesOf(stage: Stage): Promise<number> {
  const { webhook_stats: stats } = await stage.foreman(["status"]);

  return positiveInteger(isRecord(stats) ? stats : {}, "deliveries_total");
}

/** Files an issue that only a poll can find, and ends `foremand` while its webhooks are lost. */
async function missWebhooks(stage: Stage, check: Check): Promise<FiledIssue> {
  const before = await deliveriesOf(stage);
  const cursor = await eventCursor(stage);
  const missed = await fileIssue(stage, {
    title: "Discover an issue without a webhook",
    milestone: MILESTONE,
    file: TARGETS.clean,
  });
  await waitForReady(stage, missed);
  await waitForEvent(
    stage,
    [cursor, "became_ready"],
    ({ issue }) => issue === missed.number,
  );
  const after = await deliveriesOf(stage);
  check(
    "catch-up: delta sync finds the issue without any webhook delivery",
    after === before,
    { before, after },
  );
  const { before: killed, after: successor } = await stage.killForemand();
  check(
    "catch-up: foremand restarts after SIGKILL and still plans the issue",
    killed !== successor && (await isReady(stage, missed)),
    { killed, successor },
  );

  return missed;
}

async function catchUp(stage: Stage, check: Check): Promise<void> {
  const { webhooks } = stage.github;
  const sent = webhooks.deliveries.length;
  const missed = await webhooks.withhold(() => missWebhooks(stage, check));
  const lost = webhooks.deliveries
    .slice(sent)
    .filter(({ outcome }) => outcome === "withheld");
  check(
    "catch-up: the webhook of that issue was lost",
    lost.some(
      ({ event, subject }) => event === "issues" && subject === missed.number,
    ),
    lost,
  );
  await checkLiveDelivery(stage, check);
}

async function checkLiveDelivery(stage: Stage, check: Check): Promise<void> {
  const cursor = await eventCursor(stage);
  const { number } = await fileIssue(stage, {
    title: "Receive an issue through a live webhook",
    milestone: MILESTONE,
    file: TARGETS.armed,
  });
  await waitForEvent(
    stage,
    [cursor, "became_ready"],
    ({ issue }) => issue === number,
  );
  await checkDelivered(stage, check, [
    "catch-up after the loss",
    [{ event: "issues", action: "opened", subject: number }],
  ]);
}

const isReady = (stage: Stage, issue: FiledIssue) =>
  waitForReady(stage, issue).then(
    () => true,
    () => false,
  );

export async function racesConflictsAndCatchup(
  stage: Stage,
  check: Check,
): Promise<void> {
  await requestChangesOnce(stage, check);
  await resolveRace(stage, check);
  await catchUp(stage, check);
}
