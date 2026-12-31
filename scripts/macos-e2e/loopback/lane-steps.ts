import { rows, text, type Fields } from "../../packaging/json-fields.ts";
import { planEnvironment, type LanePlan } from "../drivers/implement-lane.ts";
import type { LaneAccount } from "../lib/accounts.ts";
import { PublicFailure, recordDiagnostic } from "../lib/failure.ts";
import { FIXTURE_REPO, ROUTED_ROUTE } from "../lib/fixture.ts";
import { outlastPressure } from "../lib/foreman.ts";
import { until, type Clock } from "../lib/process.ts";
import { nullUnlessViolation } from "../lib/schema-guard.ts";
import { endedTooEarly, withCleanup } from "../lib/repository.ts";
import { DASHBOARD_PAGE, DASHBOARD_SCENARIO } from "./fixture-repository.ts";
import { MAINTAINER } from "./identities.ts";
import { DEFAULT_BRANCH, type Pull } from "./model.ts";
import type { Stage } from "./stage.ts";

export const LONG_WAIT_MS = 120_000;

/** Polls the fake GitHub's memory, which changes without any request of this process. */
export const settled = <T>(
  description: string,
  probe: () => T | false | undefined,
): Promise<T> =>
  until(description, () => Promise.resolve(probe()), {
    timeoutMs: LONG_WAIT_MS,
  });

const HOLD_LABEL = "foreman: hold";

export interface FiledIssue {
  number: number;
  milestone: string;
  base: string;
  file: string;
}

interface IssueRequest {
  title: string;
  milestone: string;
  file: string;
  /** Files a design issue for this product issue. */
  designFor?: number;
}

function issueBody({ file, designFor }: IssueRequest, base: string): string {
  const visual =
    file === DASHBOARD_PAGE
      ? [
          `- Visual scenario: ${DASHBOARD_SCENARIO}`,
          "  Rendered element: Draft release notes task row",
        ]
      : [];

  return [
    "## Goal",
    "Exercise the synthetic fixture.",
    "",
    "## Done when",
    "- [ ] The change is merged.",
    "",
    "## Out of scope",
    "Everything else.",
    "",
    "## Choices made",
    "Use the scripted harness.",
    ...visual,
    "",
    "## Foreman",
    "```yaml",
    ...(designFor === undefined
      ? []
      : ["design:", `  for: ${String(designFor)}`]),
    "lane:",
    `  base: ${base}`,
    `  refreshed_at: ${new Date().toISOString().replace(/\.\d+Z$/, "Z")}`,
    `  touches: ${JSON.stringify([file])}`,
    "  run_surface: none",
    "```",
    "",
  ].join("\n");
}

export async function mainHead({ github }: Stage): Promise<string> {
  const head = await github.product.branch(DEFAULT_BRANCH);
  if (head === null) throw new PublicFailure("The fixture has no main branch");

  return head;
}

export async function fileIssue(
  stage: Stage,
  request: IssueRequest,
): Promise<FiledIssue> {
  const { issues } = stage.github.product;
  const { title, milestone, file } = request;
  const base = await mainHead(stage);
  const { number } = await stage.github.exclusively(() => {
    const target =
      issues.milestones().find((entry) => entry.title === milestone) ??
      issues.createMilestone(milestone);

    return issues.create(
      {
        title,
        body: issueBody(request, base),
        labels: [
          file === DASHBOARD_PAGE ? "area: ui" : "area: app",
          "priority: p2",
          "spec: ready",
        ],
        milestone: target.number,
        type: "Task",
      },
      MAINTAINER,
    );
  });

  return { number, milestone, base, file };
}

const scoped = ({ milestone }: Pick<FiledIssue, "milestone">) => [
  "plan",
  FIXTURE_REPO,
  "--milestone",
  milestone,
];

/** Returns null while foremand has not yet synced what the goal refers to. */
export const planOf = (
  stage: Pick<Stage, "foreman">,
  goal: Pick<FiledIssue, "milestone">,
  timeoutMs: number,
): Promise<Fields | null> =>
  stage
    .foreman(scoped(goal), {
      allowFailure: true,
      timeoutMs,
    })
    .catch(nullUnlessViolation);

const listed = (plan: Fields | null, key: string) =>
  plan?.[key] === undefined ? [] : rows(plan, key);

export async function waitForReady(
  stage: Pick<Stage, "foreman">,
  issue: FiledIssue,
): Promise<void> {
  let last: Fields | null = null;
  try {
    await until(
      `issue #${String(issue.number)} to be ready`,
      async (timeoutMs) => {
        last = await planOf(stage, issue, timeoutMs);

        return listed(last, "ready").some(
          ({ number, admitted }) =>
            number === issue.number && admitted === true,
        );
      },
    );
  } catch (error) {
    recordDiagnostic("plan", last);
    throw error;
  }
}

export interface LaunchedLane {
  issue: number;
  account: LaneAccount;
  attemptId: string;
  workspace: string;
  plan: LanePlan;
}

type LaneHost = Pick<Stage, "foreman" | "laneEnvironment" | "mirror">;

const laneFlags = (
  stage: LaneHost,
  account: LaneAccount,
  plan: LanePlan,
): string[] =>
  [
    "FOREMAN_E2E_LANE=implement",
    `FOREMAN_E2E_REPO=${FIXTURE_REPO}`,
    `FOREMAN_E2E_MIRROR=${stage.mirror}`,
    planEnvironment(plan),
    ...stage.laneEnvironment(account),
  ].flatMap((entry) => ["--env", entry]);

export async function launch(
  stage: LaneHost,
  issue: FiledIssue,
  options: Pick<LanePlan, "after" | "requestChanges" | "gate"> & {
    account?: LaneAccount;
    /** Without pins, Foreman must choose this account and a route by itself. */
    pinned?: boolean;
    branch?: string;
    /** Replaces the text that the lane writes into its file. */
    note?: string;
    clock?: Clock;
  },
): Promise<LaunchedLane> {
  const {
    account = "primary",
    pinned = true,
    branch,
    note,
    clock,
    ...rest
  } = options;
  const { number, file } = issue;
  const plan: LanePlan = {
    ...rest,
    issue: number,
    file,
    branch: branch ?? `test/${String(number)}-lane`,
    note: note ?? `Synthetic lane change for #${String(number)}`,
  };
  await waitForReady(stage, issue);
  const route = account === "routed" ? ROUTED_ROUTE : "claude";
  const command = [
    "launch",
    FIXTURE_REPO,
    String(number),
    ...(pinned ? ["--account", account, "--route", route] : []),
    ...laneFlags(stage, account, plan),
  ];
  const report = await outlastPressure(
    `lane #${String(number)}`,
    () => stage.foreman(command),
    { clock },
  );
  const [launched] = rows(report, "launched");
  if (!launched) throw new PublicFailure("foreman launch started no lane");

  return {
    issue: number,
    account,
    attemptId: text(launched, "attempt_id"),
    workspace: text(launched, "workspace_path"),
    plan,
  };
}

const resume = (
  stage: LaneHost,
  { attemptId, account, issue }: LaunchedLane,
  [reason, plan]: readonly ["conflict" | "check_failed", LanePlan],
): Promise<Fields> => {
  const command = ["resume", "--attempt-id", attemptId, "--reason", reason];
  const flags = laneFlags(stage, account, plan);

  return outlastPressure(`lane #${String(issue)}`, () =>
    stage.foreman([...command, ...flags]),
  );
};

/** Takes an issue whose lane ended out of the goal. */
export async function dropIssue(
  stage: Stage,
  { number }: FiledIssue,
): Promise<void> {
  await stage.foreman(["retire", FIXTURE_REPO, String(number), "--founder"]);
  await stage.github.exclusively(() =>
    stage.github.product.issues.update(
      number,
      { state: "closed", stateReason: "not_planned" },
      MAINTAINER,
    ),
  );
}

/** Wakes a lane for a conflict. Its new run replaces a pull request on a fresh branch. */
export async function resumeForConflict(
  stage: Stage,
  lane: LaunchedLane,
  supersedes: NonNullable<LanePlan["supersedes"]>,
): Promise<{ report: Fields; branch: string }> {
  const branch = `${lane.plan.branch}-after-${String(supersedes.pull)}`;
  const plan = { ...lane.plan, branch, supersedes };
  const report = await resume(stage, lane, ["conflict", plan]);

  return { report, branch };
}

/** Wakes a parked lane for a failed check. Its new run pushes a fix to the same pull request. */
export const resumeForCheck = (
  stage: LaneHost,
  lane: LaunchedLane,
  repairs: NonNullable<LanePlan["repairs"]>,
): Promise<Fields> =>
  resume(stage, lane, ["check_failed", { ...lane.plan, repairs }]);

export async function laneRecord(
  stage: Pick<Stage, "foreman">,
  { attemptId }: LaunchedLane,
): Promise<Fields> {
  const lanes = await stage.foreman(["lanes", FIXTURE_REPO, "--all"]);
  const record = rows(lanes, "lanes").find(
    ({ attempt_id }) => attempt_id === attemptId,
  );
  if (!record) throw new PublicFailure("Foreman lost a scripted lane");

  return record;
}

const ENDED = ["exited", "merged", "retired"];

/** Fails with the code that the scripted harness recorded. */
async function failEnded(
  stage: Pick<Stage, "marker">,
  lane: LaunchedLane,
): Promise<never> {
  throw endedTooEarly(lane.issue, await stage.marker(lane, "error"));
}

export const waitForLane = (
  stage: Pick<Stage, "foreman" | "marker">,
  lane: LaunchedLane,
  state: string,
): Promise<Fields> =>
  until(
    `lane #${String(lane.issue)} to be ${state}`,
    async () => {
      const record = await laneRecord(stage, lane);
      if (record.state === state) return record;
      if (record.state === "exited") return failEnded(stage, lane);

      return false;
    },
    { timeoutMs: LONG_WAIT_MS },
  );

/** Lets a lane go on that waits for the suite. */
export const release = (
  stage: Pick<Stage, "touch">,
  { account, workspace }: Pick<LaunchedLane, "account" | "workspace">,
) => stage.touch(account, `${workspace}/.foreman-e2e-release`);

/** Waits for the pull request that a live lane opens from `branch`. */
export const lanePull = (
  stage: Stage,
  lane: LaunchedLane,
  branch = lane.plan.branch,
): Promise<Pull> =>
  until(
    `lane #${String(lane.issue)} to open its pull request`,
    async () => {
      const { pulls } = stage.github.product;
      const found = pulls.all().find(({ headRef }) => headRef === branch);
      if (found) return found;
      const { state } = await laneRecord(stage, lane);

      return state === "exited" && failEnded(stage, lane);
    },
    { timeoutMs: LONG_WAIT_MS },
  );

/**
 * Stops a lane that is still live after `work`, so that no scripted harness outlives its step, and
 * then removes the capability that it recorded.
 */
export const withLane = <T>(
  stage: Pick<Stage, "foreman" | "discardCapability">,
  lane: LaunchedLane,
  work: () => Promise<T>,
): Promise<T> =>
  withCleanup(work, async () => {
    const record = laneRecord(stage, lane);
    const { state } = await record.catch(() => ({ state: "" }));
    if (!ENDED.includes(String(state)))
      await stage
        .foreman(["stop", FIXTURE_REPO, String(lane.issue)])
        .catch(() => null);
    await withCleanup(
      () => record.catch(nullUnlessViolation),
      () => stage.discardCapability(lane.account),
    );
  });

export const eventCursor = async (stage: Stage): Promise<number> => {
  const { event_cursor: cursor } = await stage.foreman(["status"]);
  if (typeof cursor !== "number")
    throw new PublicFailure("foreman status has no event cursor");

  return cursor;
};

export const waitForEvent = (
  stage: Stage,
  [since, type]: readonly [number, string],
  matches: (event: Fields) => boolean,
): Promise<Fields> =>
  until(
    `the event ${type}`,
    async () =>
      (await stage.events(since)).find(
        (event) => event.type === type && matches(event),
      ),
    { timeoutMs: LONG_WAIT_MS },
  );

export const waitForMain = (stage: Stage, sha: string) =>
  until("foremand to observe the new main commit", async () =>
    rows(await stage.foreman(["status"]), "repos").some(
      ({ repo, default_sha }) => repo === FIXTURE_REPO && default_sha === sha,
    ),
  );

const openNotices = async (stage: Pick<Stage, "foreman">) =>
  rows(await stage.foreman(["status"]), "open_notices");

export const noticeOpen = async (stage: Stage, id: unknown) =>
  (await openNotices(stage)).some(({ notice_id }) => notice_id === id);

/** Waits for the notice that asks the founder to resume a parked lane for a failed check. */
export const wakeNotice = (
  stage: Pick<Stage, "foreman">,
  { attemptId, pull }: { attemptId: string; pull: number },
  clock?: Clock,
): Promise<Fields> =>
  until(
    "the wake notice of the failed check",
    async () =>
      (await openNotices(stage)).find(
        ({ notice_id, kind, pr }) =>
          notice_id === `wake-${attemptId}-${String(pull)}-check_failed` &&
          kind === "action_required" &&
          pr === pull,
      ),
    { clock },
  );

/** Holds an issue through its label, or releases it, and waits until foremand has seen that. */
export async function setHold(
  stage: Stage,
  issue: FiledIssue,
  held: boolean,
): Promise<void> {
  const { github } = stage;
  const { issues } = github.product;
  await github.exclusively(() =>
    held
      ? issues.label(issue.number, [HOLD_LABEL], MAINTAINER)
      : issues.unlabel(issue.number, HOLD_LABEL, MAINTAINER),
  );
  await github.webhooks.drain();
}
