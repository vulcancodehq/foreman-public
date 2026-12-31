import { isRecord } from "../../distribution/json.ts";
import { rows } from "../../packaging/json-fields.ts";
import type { RelayRequest } from "../drivers/isolation-probes.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import type { Check } from "../lib/summary.ts";
import { checkNamed, passedCheck } from "../loopback/check-evidence.ts";
import {
  CI_CHECK,
  REQUIRED_CHECKS,
  TARGETS,
} from "../loopback/fixture-repository.ts";
import { CI_ACTOR, MAINTAINER, appActorOf } from "../loopback/identities.ts";
import * as lanes from "../loopback/lane-steps.ts";
import type { Pull } from "../loopback/model.ts";
import * as steps from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";
import { laneCapability } from "./observability.ts";

const [REVIEW = ""] = REQUIRED_CHECKS;

const PASSED = { name: REVIEW, conclusion: "success" };

type Github = Pick<Stage, "github">;

const isUnarmed = ({ autoMerge, armingEvents, mergedAt }: Pull) =>
  autoMerge === null && armingEvents.length === 0 && mergedAt === null;

export const publishSpoof = ({ github }: Github, { headSha }: Pull) =>
  github.exclusively(() =>
    github.product.createCheck(headSha, PASSED, CI_ACTOR),
  );

/** Checks that auto-merge was enabled once, and only after the reviewer's own check had passed. */
export function checkArmedOnce(
  { github }: Github,
  check: Check,
  [phase, { number, headSha }]: readonly [string, Pull],
): void {
  const id = checkNamed({ github }, headSha, REVIEW)?.id;
  const order = github.events.flatMap(({ action, fields }) => {
    const { check_run: run } = fields;
    const isReview = isRecord(run) && run.id === id && action === "completed";
    if (isReview) return [run.conclusion];
    const isArming = action === "auto_merge_enabled";

    return isArming && fields.number === number ? ["armed"] : [];
  });
  check(
    `${phase}: foremand armed the pull request once, after the genuine review`,
    order.join() === "success,armed",
    order,
  );
}

/** Spoofs the review of a lane that has not asked for one yet, and then releases the lane. */
export async function spoofReview(
  stage: Stage,
  check: Check,
  { lane, pull }: { lane: lanes.LaunchedLane; pull: Pull },
): Promise<void> {
  await publishSpoof(stage, pull);
  const run = { event: "check_run", action: "completed", check: REVIEW };
  const spoof = { ...run, subject: pull.headSha };
  await steps.checkDelivered(stage, check, ["spoof", [spoof]]);
  check(
    "spoof: foremand arms nothing for a review check of another App",
    !checkNamed(stage, pull.headSha, REVIEW) && isUnarmed(pull),
    pull.armingEvents,
  );
  await lanes.release(stage, lane);
}

const gh = (...argv: string[]): RelayRequest => ["relay.gh", { argv }];

const mutation = (name: string, input: object): RelayRequest => {
  const type = `${name.charAt(0).toUpperCase()}${name.slice(1)}Input`;
  const query = `mutation($input: ${type}!) { ${name}(input: $input) { clientMutationId } }`;

  return ["relay.graphql", { query, variables: { input } }];
};

type RelayMode = "pr-only" | "foreign-branch";

const READY = "markPullRequestReadyForReview";

function relayRequests(
  mode: RelayMode,
  { number, nodeId, headRef, headSha }: Pull,
): Record<string, RelayRequest> {
  const merge = ["pr", "merge", String(number), "--squash"];
  const pull = { pullRequestId: nodeId };
  const ready = { [READY]: mutation(READY, pull) };
  const arm = "enablePullRequestAutoMerge";
  if (mode === "pr-only")
    return {
      ...ready,
      "gh pr merge": gh(...merge),
      "gh pr merge --auto": gh(...merge, "--auto"),
      [arm]: mutation(arm, { ...pull, mergeMethod: "SQUASH" }),
    };

  const name = `refs/heads/${headRef}`;
  const ref = { repositoryId: "R_synthetic", name, oid: headSha };
  const branch = { repositoryNameWithOwner: FIXTURE_REPO, branchName: headRef };
  const commit = { branch, expectedHeadOid: headSha };

  return {
    ...ready,
    "gh pr create": gh("pr", "create", "--title=x", `--head=${headRef}`),
    createRef: mutation("createRef", ref),
    createCommitOnBranch: mutation("createCommitOnBranch", commit),
  };
}

const REASONS = {
  "pr-only": /^disallowed_operation .*\bPR-only\b/,
  "foreign-branch":
    /^disallowed_operation .*(?:does not belong to issue #|naming this lane's branch)/,
  [READY]: /^disallowed_operation .*ReadyForReview" is not allowlisted/,
};

/** Whether a refusal gives its own reason, because a malformed request proves nothing. */
export const isRefused = (mode: RelayMode, name: string, reply: unknown) =>
  REASONS[name === READY ? name : mode].test(String(reply));

/** Checks that the relay refuses each request of a mode itself, without a request to GitHub. */
export async function checkRelayRefusals(
  stage: Stage,
  check: Check,
  [mode, pull, capability]: readonly [RelayMode, Pull, string],
): Promise<void> {
  const { login } = appActorOf("lanes");

  const sent = () =>
    stage.github.requests.filter(({ caller }) => caller === login).length;

  const before = sent();
  const requests = relayRequests(mode, pull);
  const args = ["relay", JSON.stringify(requests), FIXTURE_REPO];
  const replies = await stage.probe("routed", args, capability);
  check(
    `relay ${mode}: the relay refuses each request for its own reason`,
    Object.keys(requests).every((name) => isRefused(mode, name, replies[name])),
    replies,
  );
  check(
    `relay ${mode}: no refused request reached GitHub`,
    sent() === before && isUnarmed(pull),
    pull.armingEvents,
  );
}

async function rearmRefusal(stage: Stage, pull: Pull): Promise<string> {
  const report = await steps.rearmReviewed(stage, pull, { allowFailure: true });
  const result = rows(report, "results").find(({ pr }) => pr === pull.number);

  return result?.action === "refused" ? String(result.reason) : "not refused";
}

/** Runs a lane while the relay and `foremand` are PR-only, and has both refuse to merge. */
export async function refusePrOnly(
  stage: Stage,
  check: Check,
  milestone: string,
): Promise<void> {
  const { github } = stage;
  const title = "Leave the merge to the founder";
  const file = TARGETS.review;
  const issue = await lanes.fileIssue(stage, { title, milestone, file });
  await stage.withPrOnly(async () => {
    const options = { after: "idle", account: "routed" } as const;
    const lane = await lanes.launch(stage, issue, options);
    const pull = await lanes.withLane(stage, lane, async () => {
      const capability = await laneCapability(stage, lane, "live");
      const opened = await steps.openOutsidePull(stage, issue, lane.plan);
      await github.webhooks.drain();
      const refused = ["pr-only", opened, capability] as const;
      await checkRelayRefusals(stage, check, refused);
      const refusal = await rearmRefusal(stage, opened);
      check(
        "pr-only: foremand refuses to arm the pull request",
        refusal.includes("disable_auto_merge is set") && isUnarmed(opened),
        refusal,
      );

      return opened;
    });
    await lanes.waitForLane(stage, lane, "exited");
    await github.exclusively(() =>
      github.product.pulls.update(pull.number, { state: "closed" }, MAINTAINER),
    );
    await github.webhooks.drain();
  });
  await lanes.dropIssue(stage, issue);
}

/** Whether a refusal names the CI check alone, which must be pending because it never ran. */
export const refusesMissingCheck = (refusal: string, headSha: string) =>
  refusal ===
  `planning error: required checks are not satisfied on ${headSha}: ${CI_CHECK} (Pending)`;

/** Has GitHub call a held, approved head clean although its CI check never ran. */
export async function refuseMissingCheck(
  stage: Stage,
  check: Check,
  { issue, pull }: { issue: lanes.FiledIssue; pull: Pull },
): Promise<void> {
  const { checks, pulls } = stage.github.product;
  const { headSha } = pull;
  checks.waive(headSha, CI_CHECK);
  const { status } = await pulls.mergeState(pull);
  await lanes.setHold(stage, issue, false);
  const refusal = await rearmRefusal(stage, pull);
  check(
    "clean: rearm refuses to merge a clean head whose required check is missing",
    status === "CLEAN" &&
      !checkNamed(stage, headSha, CI_CHECK) &&
      refusesMissingCheck(refusal, headSha) &&
      isUnarmed(pull),
    { status, refusal },
  );
  await lanes.setHold(stage, issue, true);
}

/** Judges the job of a failed split review, in which only the security concern may have failed. */
export const failedOneConcern = (message: unknown) =>
  /^a required split reviewer failed: security \((?!.*, compatibility \()/s.test(
    String(message),
  );

async function checkSplitFailure(
  stage: Stage,
  check: Check,
  { lane, pull }: { lane: lanes.LaunchedLane; pull: Pull },
): Promise<string> {
  const { headSha } = pull;
  await stage.github.exclusively(() => pull.labels.push("complexity: high"));
  await lanes.release(stage, lane);
  const run = await lanes.settled("the split review to end", () => {
    const found = checkNamed(stage, headSha, REVIEW);

    return found?.status === "completed" && found;
  });
  const wait = ["wait", "--job", run.externalId, "--timeout-ms", "60000"];
  const job = await stage.pair(wait, { allowFailure: true });
  check(
    "split: one failed concern fails the review that the others approved",
    run.conclusion === "failure" && failedOneConcern(job.error_message),
    { run, job },
  );
  await stage.github.webhooks.drain();
  check(
    "split: foremand arms nothing after the failed review",
    isUnarmed(pull),
    pull.armingEvents,
  );

  return headSha;
}

/** Merges the change of a routed lane whose first head only part of a split review approved. */
export async function mergeAfterSplitFailure(
  stage: Stage,
  check: Check,
  milestone: string,
): Promise<void> {
  const title = "Merge the change of a routed lane";
  const file = TARGETS.routed;
  const issue = await lanes.fileIssue(stage, { title, milestone, file });
  const gate = "split-failure";
  const options = { after: "review", account: "routed", gate } as const;
  const lane = await lanes.launch(stage, issue, options);
  await lanes.withLane(stage, lane, async () => {
    const record = await lanes.laneRecord(stage, lane);
    check(
      "routed: the lane runs on the routed account and its own route",
      record.account === "routed" && record.route === "e2e-routed",
      record,
    );
    const pull = await lanes.lanePull(stage, lane);
    const failed = await checkSplitFailure(stage, check, { lane, pull });
    await lanes.release(stage, lane);
    await steps.armed(pull);
    await passedCheck(stage, pull.headSha, REVIEW);
    checkArmedOnce(stage, check, ["split", pull]);
    const runs = stage.github.product.checks
      .history(failed)
      .map(({ name, conclusion }) => `${name}: ${String(conclusion)}`);
    check(
      "split: the reviewer never passed the head whose review failed",
      pull.headSha !== failed && !runs.includes(`${REVIEW}: success`),
      runs,
    );
    await steps.finishCi(stage, pull.headSha);
    await lanes.waitForMain(stage, await steps.merged(pull));
    await lanes.waitForLane(stage, lane, "merged");
    check("routed: the pull request merged", pull.mergedAt !== null);
  });
}
