import { jsonRecord } from "../../distribution/json.ts";
import { positiveInteger, text } from "../../packaging/json-fields.ts";
import { changedFixture, pullBody } from "../drivers/fixture-change.ts";
import { PublicFailure } from "../lib/failure.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import type { Check } from "../lib/summary.ts";
import { CI_CHECK, DASHBOARD_PAGE } from "./fixture-repository.ts";
import { CI_ACTOR, MAINTAINER, appActorOf } from "./identities.ts";
import { type FiledIssue, settled } from "./lane-steps.ts";
import {
  DEFAULT_BRANCH,
  closingReferences,
  type AutoMerge,
  type Pull,
} from "./model.ts";
import type { Stage } from "./stage.ts";
import { missingDeliveries, type RequiredDelivery } from "./webhooks.ts";

export const armed = (pull: Pull): Promise<AutoMerge> =>
  settled(
    `auto-merge of pull request #${String(pull.number)}`,
    () => pull.autoMerge ?? undefined,
  );

export const merged = (pull: Pull): Promise<string> =>
  settled(
    `pull request #${String(pull.number)} to merge`,
    () => pull.mergeSha ?? undefined,
  );

/** Publishes the required check that stands for the fixture's outside CI. */
export async function finishCi({ github }: Stage, sha: string): Promise<void> {
  await github.exclusively(() =>
    github.product.createCheck(
      sha,
      { name: CI_CHECK, status: "completed", conclusion: "success" },
      CI_ACTOR,
    ),
  );
}

/** Opens a pull request that no lane owns, from a branch at the issue's base commit. */
export async function openOutsidePull(
  { github }: Stage,
  issue: FiledIssue,
  { branch, evidence }: { branch: string; evidence?: "pass" | "fail" },
): Promise<Pull> {
  const { product } = github;
  const { number, base, file } = issue;
  const author = appActorOf("control");
  const source = await product.git.resolve(`${base}:${file}`, "object");
  if (source === null) throw new PublicFailure("The fixture lacks a file");
  const contents = (await product.git.blob(source)).toString("utf8");
  const note = `Synthetic outside change for #${String(number)}`;

  return github.exclusively(async () => {
    await product.createBranch(branch, base, author);
    const head = await product.commit(
      branch,
      {
        parent: base,
        files: [
          {
            path: file,
            contents: Buffer.from(changedFixture(file, contents, note)),
          },
        ],
        message: `test: change the fixture for #${String(number)}`,
      },
      author,
    );

    return product.pulls.create(
      {
        title: `test: change the fixture for #${String(number)}`,
        body: outsideBody(issue, head, evidence),
        head: branch,
        base: DEFAULT_BRANCH,
        draft: false,
      },
      author,
    );
  });
}

export const outsideBody = (
  { number, file }: FiledIssue,
  head: string,
  evidence?: "pass" | "fail",
) =>
  pullBody({
    issue: number,
    head,
    evidence,
    screens: file === DASHBOARD_PAGE,
  });

const revision = ({ number, headSha }: Pull, base: string) => [
  "--repo",
  FIXTURE_REPO,
  "--pr",
  String(number),
  "--head",
  headSha,
  "--base",
  base,
];

/** Runs the real reviewer as the founder and returns its verdict. */
export async function reviewPull(
  stage: Stage,
  pull: Pull,
  scope: "full" | "rebase" = "full",
): Promise<string> {
  const review = await stage.pair([
    "review",
    ...revision(pull, pull.baseSha),
    "--base-ref",
    DEFAULT_BRANCH,
    "--scope",
    scope,
    "--timeout-ms",
    "60000",
    "--wait",
  ]);

  return text(review, "verdict");
}

/** Rearms a pull request that the founder reviewed, which no lane attempt is linked to. */
export const rearmReviewed = (
  stage: Pick<Stage, "foreman">,
  { number }: Pick<Pull, "number">,
) =>
  stage.foreman([
    "rearm",
    FIXTURE_REPO,
    "--pr",
    String(number),
    "--confirm-unlinked",
  ]);

export const mergePlan = (
  stage: Stage,
  pull: Pull,
  { base, identity }: { base: string; identity: string },
) =>
  stage.pair(
    [
      "merge-plan",
      ...revision(pull, base),
      "--base-ref",
      DEFAULT_BRANCH,
      "--default-branch",
      DEFAULT_BRANCH,
      "--declaration-identity",
      identity,
    ],
    { allowFailure: true },
  );

export const statusQa = (stage: Stage, pull: Pull) =>
  stage.pair(["status-qa", "--founder", ...revision(pull, pull.baseSha)], {
    allowFailure: true,
  });

export const mergeOutside = async (
  { github }: Stage,
  pull: Pull,
): Promise<string> => {
  await github.exclusively(() =>
    github.product.pulls.merge(pull, pull.headSha, MAINTAINER),
  );

  return merged(pull);
};

/** Closes a pull request and its issues, so that they take no lane slot from a later step. */
export const abandon = ({ github }: Stage, { number, body }: Pull) =>
  github.exclusively(async () => {
    const { pulls, issues } = github.product;
    await pulls.update(number, { state: "closed" }, MAINTAINER);
    for (const issue of closingReferences(body))
      issues.update(
        issue,
        { state: "closed", stateReason: "not_planned" },
        MAINTAINER,
      );
  });

/**
 * The head that a pull request opened with, which a later push does not change. A pull request is
 * visible before its opening event, so this reads after the request that opens it.
 */
export const openedHead = (
  { github }: Pick<Stage, "github">,
  { number }: Pick<Pull, "number">,
): Promise<string> =>
  github.exclusively(() => {
    const opened = github.events
      .filter(
        ({ event, action }) => event === "pull_request" && action === "opened",
      )
      .map(({ fields }) => jsonRecord(fields.pull_request))
      .find((pull) => pull.number === number);

    return text(jsonRecord(opened?.head), "sha");
  });

type Reviewed = Pick<Pull, "number" | "headSha">;

/** The webhooks of a reviewed pull request and of the checks that a scenario judges on its head. */
export const reviewedWebhooks = (
  { number, headSha }: Reviewed,
  checks: readonly string[],
): RequiredDelivery[] => [
  { event: "pull_request", action: "opened", subject: number },
  { event: "pull_request_review", action: "submitted", subject: number },
  ...checks.map((name) => ({
    event: "check_run",
    action: "completed",
    subject: headSha,
    check: name,
  })),
];

/** Fails when `foremand` did not accept a webhook that a poll could otherwise stand in for. */
export async function checkDelivered(
  { github }: Pick<Stage, "github">,
  check: Check,
  [label, required]: readonly [string, readonly RequiredDelivery[]],
): Promise<void> {
  await github.webhooks.drain();
  const missing = missingDeliveries(github.webhooks.deliveries, required);
  check(
    `${label}: foremand accepted each webhook that the step needs`,
    missing.length === 0,
    missing,
  );
}

export const appId = (name: "control" | "qa" | "reviewer") =>
  positiveInteger({ id: appActorOf(name).app?.id }, "id");
