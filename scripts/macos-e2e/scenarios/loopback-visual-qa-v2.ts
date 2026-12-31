import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { rows, text, type Fields } from "../../packaging/json-fields.ts";
import { withRestored } from "../lib/configure.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { until } from "../lib/process.ts";
import type { Check } from "../lib/summary.ts";
import {
  GATE,
  checkNamed,
  classified,
  passedCheck,
} from "../loopback/check-evidence.ts";
import {
  CI_CHECK,
  DASHBOARD_PAGE,
  LOOPBACK_CONTRACT,
  REQUIRED_CHECKS,
} from "../loopback/fixture-repository.ts";
import { CI_ACTOR, MAINTAINER, appActorOf } from "../loopback/identities.ts";
import * as lanes from "../loopback/lane-steps.ts";
import { DEFAULT_BRANCH, type Pull } from "../loopback/model.ts";
import * as steps from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";

type Github = Pick<Stage, "github">;

const [REVIEW = ""] = REQUIRED_CHECKS;
const WITH_GATE = [...REQUIRED_CHECKS, GATE];
/** Fills so much of the screen that the scripted vision rejects it. */
const REJECTED_NOTE = "Synthetic rejected change ".repeat(20).trim();

/** When the reviewer App first approved a head, or undefined while it has not. */
export function approvedAtMs({ github }: Github, headSha: string) {
  const approval = github.events.find(
    ({ action, sender, fields: { check_run: run } }) =>
      action === "completed" &&
      sender === appActorOf("reviewer") &&
      isRecord(run) &&
      run.name === REVIEW &&
      run.head_sha === headSha &&
      run.conclusion === "success",
  );

  return approval && github.emittedAtMs.get(approval);
}

/** Whether a head was assessed, and no assessment of it began before the approval. */
export const beganAfter = (
  assessments: readonly Fields[],
  approvedAt = Infinity,
) =>
  assessments.length > 0 &&
  assessments.every(({ started_at_ms: at }) => Number(at) >= approvedAt);

export async function checkAssessedAfterReview(
  stage: Stage,
  check: Check,
  { number, headSha }: Pull,
): Promise<void> {
  const approvedAt = approvedAtMs(stage, headSha);
  const assessments = await stage.qaAssessments(number, headSha);
  check(
    "ui: Visual QA starts only after Pair review approves the head",
    beganAfter(assessments, approvedAt),
    { assessments, approvedAt },
  );
}

const visionInvoked = (run: Fields) =>
  jsonRecord(JSON.parse(text(run, "result_json"))).vision_invoked;

export const reusesPass = (first: Fields, second: Fields) =>
  second.verdict === "passed" &&
  second.reused_from_run === first.run_id &&
  second.actual_screenshot_sha256 === first.actual_screenshot_sha256 &&
  visionInvoked(second) === false;

/** Whether the vision model itself found a blocking discrepancy, and not only gave no answer. */
export const isRejection = (run: Fields, conclusion?: string | null) =>
  run.verdict === "failed" &&
  visionInvoked(run) === true &&
  conclusion === "failure";

/** Pushes a change to the screen's file that no browser shows. */
export async function pushUnseenChange(
  { github }: Github,
  pull: Pick<Pull, "headSha" | "headRef">,
): Promise<string> {
  const { headSha: parent, headRef } = pull;
  const { product } = github;
  const blob = await product.git.resolve(
    `${parent}:${DASHBOARD_PAGE}`,
    "object",
  );
  const page = await product.git.blob(String(blob));
  const contents = Buffer.concat([page, Buffer.from("<!-- Unseen -->\n")]);
  const files = [{ path: DASHBOARD_PAGE, contents }];
  const change = { parent, files, message: "test: change no pixel" };

  return github.exclusively(() =>
    product.commit(headRef, change, appActorOf("control")),
  );
}

export async function checkReusedPass(
  stage: Stage,
  check: Check,
  pull: Pull,
): Promise<void> {
  const { number, headSha: before, baseSha: base } = pull;
  const first = await stage.qaRun(number, before);
  const head = await pushUnseenChange(stage, pull);
  await classified(stage, pull, { base, as: "ui" });
  await steps.reviewPull(stage, pull);
  await passedCheck(stage, head, GATE);
  const second = await stage.qaRun(number, head);
  check(
    "reuse: an unchanged screen passes on a new head without the vision model",
    pull.headSha === head && reusesPass(first, second),
    { first, second },
  );
}

const commitContract = ({ github }: Github, contents: string) =>
  github.exclusively(async () => {
    const { product } = github;
    const parent = String(await product.branch(DEFAULT_BRANCH));
    const path = ".github/foreman.yml";
    const files = [{ path, contents: Buffer.from(contents) }];
    const change = { parent, files, message: "ci: change the contract" };

    return product.commit(DEFAULT_BRANCH, change, MAINTAINER);
  });

/**
 * Runs `work` while the contract and the branch rules require Visual QA. The rules change first and
 * are restored last, because the contract may name no check that they do not require.
 */
export function withRequiredGate<T>(
  stage: Github,
  work: (main: string) => Promise<T>,
): Promise<T> {
  const { protection } = stage.github.product;
  const { requiredChecks } = protection;
  const contract = LOOPBACK_CONTRACT.replace(
    `[${REQUIRED_CHECKS.join(", ")}]`,
    `[${WITH_GATE.join(", ")}]`,
  );

  const restoreRules = () => {
    protection.requiredChecks = requiredChecks;

    return Promise.resolve();
  };

  return withRestored(async () => {
    protection.requiredChecks = WITH_GATE;

    return work(await commitContract(stage, contract));
  }, [() => commitContract(stage, LOOPBACK_CONTRACT), restoreRules]);
}

/** Waits until `foremand` knows the rules too, because it arms nothing under a refused contract. */
async function waitForRules(stage: Stage, main: string): Promise<void> {
  await lanes.waitForMain(stage, main);
  await until("the contract to match the branch rules", async (timeoutMs) => {
    const options = { allowFailure: true, timeoutMs };
    const lint = await stage
      .foreman(["lint", FIXTURE_REPO], options)
      .catch(() => null);

    return (
      Array.isArray(lint?.findings) &&
      rows(lint, "findings").every(
        ({ rule }) => rule !== "merge-check-not-required",
      )
    );
  });
}

type Health = readonly [commit: string, status: "failed" | "passed"];

/** Whether the newest completed health of main is this result of `commit`. */
export function isHealth(status: Fields, [commit, expected]: Health): boolean {
  const repo = rows(status, "repos").find(
    (entry) => entry.repo === FIXTURE_REPO,
  );
  const health = jsonRecord(repo?.main_health ?? {});
  const completed = jsonRecord(health.last_completed ?? {});
  const { incident } = completed;
  const failing = isRecord(incident)
    ? rows(incident, "checks").map(({ name }) => name)
    : [];

  return (
    completed.commit === commit &&
    completed.status === expected &&
    failing.join() === (expected === "failed" ? CI_CHECK : "")
  );
}

const waitForHealth = (stage: Stage, health: Health) =>
  until(
    `main health to be ${health[1]}`,
    async () => isHealth(await stage.foreman(["status"]), health),
    { timeoutMs: lanes.LONG_WAIT_MS },
  );

/** Reruns the failed check while webhooks are lost, so that only a catch-up read can find it. */
async function recoverMain(
  stage: Stage,
  check: Check,
  main: string,
): Promise<void> {
  const { product, webhooks } = stage.github;
  await webhooks.withhold(async () => {
    const passed = { name: CI_CHECK, conclusion: "success" };
    await stage.github.exclusively(() =>
      Promise.resolve(product.checks.rerun(main, passed, CI_ACTOR)),
    );
    await stage.killForemand();
    await waitForHealth(stage, [main, "passed"]);
  });
  const runs = product.checks
    .latest(main)
    .filter(({ name }) => name === CI_CHECK);
  check(
    "main: a newer passing run clears the failure that GitHub still lists",
    runs.map(({ conclusion }) => conclusion).join() === "success,failure",
    runs,
  );
}

/** Whether Visual QA alone keeps an open pull request from merging. */
export async function heldByGate(
  { github: { product } }: Github,
  pull: Pull,
): Promise<boolean> {
  const { status } = await product.pulls.mergeState(pull);
  const missing = product.protection.requiredChecks.filter(
    (name) => !product.checks.satisfies(pull.headSha, name),
  );

  return (
    pull.state === "open" && status === "BLOCKED" && missing.join() === GATE
  );
}

interface Rejection {
  lane: lanes.LaunchedLane;
  pull: Pull;
  cursor: number;
}

async function checkRejected(
  stage: Stage,
  check: Check,
  { lane, pull, cursor }: Rejection,
): Promise<void> {
  const { number, headSha } = pull;
  await lanes.waitForLane(stage, lane, "parked_armed");
  await steps.finishCi(stage, headSha);
  const failed = await lanes.waitForEvent(
    stage,
    [cursor, "check_failed"],
    (event) =>
      event.pr_number === number &&
      event.head_sha === headSha &&
      event.check_name === GATE,
  );
  const { attemptId } = lane;
  await lanes.wakeNotice(stage, { attemptId, pull: number });
  const run = await stage.qaRun(number, headSha);
  const gate = checkNamed(stage, headSha, GATE);
  check(
    "rejected: the vision verdict fails the required Visual QA check",
    isRejection(run, gate?.conclusion),
    { gate, run, failed },
  );
  await stage.github.webhooks.drain();
  check(
    "rejected: only Visual QA keeps the reviewed head with passing CI unmerged",
    await heldByGate(stage, pull),
    pull,
  );
}

async function mergeRepaired(
  stage: Stage,
  check: Check,
  { lane, pull }: Rejection,
): Promise<void> {
  const { number, headSha: head, baseSha: base } = pull;
  const note = `Synthetic lane change for #${String(lane.issue)}`;
  const repairing = { ...lane, plan: { ...lane.plan, note } };
  const repairs = { pull: number, head, base, check: GATE };
  await lanes.resumeForCheck(stage, repairing, repairs);
  await lanes.waitForLane(stage, lane, "parked_armed");
  const { headSha } = pull;
  const gate = await passedCheck(stage, headSha, GATE);
  const run = await stage.qaRun(number, headSha);
  await steps.finishCi(stage, headSha);
  await lanes.waitForMain(stage, await steps.merged(pull));
  await lanes.waitForLane(stage, lane, "merged");
  check(
    "repaired: a head that the vision model approves passes and merges",
    headSha !== head &&
      pull.headSha === headSha &&
      gate.actor === appActorOf("qa") &&
      run.verdict === "passed" &&
      run.reused_from_run === null,
    { gate, run },
  );
}

/** Runs one lane on a failed main, which is only advisory, and has Visual QA reject its first head. */
export async function rejectThenApprove(
  stage: Stage,
  check: Check,
  milestone: string,
): Promise<void> {
  await withRequiredGate(stage, async (main) => {
    await waitForRules(stage, main);
    await steps.finishCi(stage, main, "failure");
    await waitForHealth(stage, [main, "failed"]);
    const title = "Change the dashboard after a rejection";
    const request = { title, milestone, file: DASHBOARD_PAGE };
    const issue = await lanes.fileIssue(stage, request);
    const cursor = await lanes.eventCursor(stage);
    const options = { after: "review", note: REJECTED_NOTE } as const;
    const lane = await lanes.launch(stage, issue, options);
    await lanes.withLane(stage, lane, async () => {
      const status = await stage.foreman(["status"]);
      check(
        "main: foreman plan and foreman launch admit work while main fails",
        issue.base === main && isHealth(status, [main, "failed"]),
        status.repos,
      );
      const pull = await lanes.lanePull(stage, lane);
      const rejection = { lane, pull, cursor };
      await checkRejected(stage, check, rejection);
      await mergeRepaired(stage, check, rejection);
    });
    await recoverMain(stage, check, main);
  });
  await waitForRules(stage, await lanes.mainHead(stage));
}
