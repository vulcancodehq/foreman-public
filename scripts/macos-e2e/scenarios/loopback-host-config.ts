import { list } from "../../packaging/json-fields.ts";
import { RESTORING, withRestored } from "../lib/configure.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { PRESSURE_WAIT } from "../lib/foreman.ts";
import { until, type Clock } from "../lib/process.ts";
import {
  FAILOVER_ORDER,
  PROVIDER_ROUTE,
  listsProviderRoute,
} from "../lib/routes.ts";
import type { Check } from "../lib/summary.ts";
import { TARGETS } from "../loopback/fixture-repository.ts";
import {
  dropIssue,
  fileIssue,
  laneRecord,
  launch,
  waitForLane,
  waitForReady,
  withLane,
  type FiledIssue,
  type LaunchedLane,
} from "../loopback/lane-steps.ts";
import type { Stage } from "../loopback/stage.ts";
import { laneCapability } from "./observability.ts";

/** What `foremand` needs for the steps of this file. */
export const HOST_SETTINGS = {
  governor: { route_failover_order: FAILOVER_ORDER },
  resume_thread_policy: "fresh_on_clean_checkpoint",
};

/** Why Foreman refuses to launch an issue on a pinned route, apart from host pressure. */
export const launchRefusal = (
  stage: Pick<Stage, "foreman">,
  { number }: Pick<FiledIssue, "number">,
  { route, clock }: { route: string; clock?: Clock },
): Promise<string> =>
  until(
    `the launch of issue #${String(number)} to be judged`,
    async () => {
      const args = ["launch", FIXTURE_REPO, String(number), "--route", route];
      const { error } = await stage.foreman([...args, "--dry-run"], {
        allowFailure: true,
      });
      const reason = typeof error === "string" ? error : "launched";

      return !reason.includes("host pressure is") && reason;
    },
    { ...PRESSURE_WAIT, clock },
  );

const CONTEXT_MODE_RE = /\bresume_context_mode="?([a-z_]+)/;

/** Waits until `foremand` logs how the only resume of an attempt treats its conversation. */
export const resumeContextMode = (
  stage: Pick<Stage, "foreman">,
  { attemptId }: Pick<LaunchedLane, "attemptId">,
  clock?: Clock,
): Promise<string> =>
  until(
    "foremand to log the resumed conversation",
    async () => {
      const args = ["logs", "daemon", "foremand", "--tail", "2000"];
      const lines = list(await stage.foreman(args), "lines").map(String);

      return lines
        .filter((line) => line.includes(attemptId))
        .map((line) => CONTEXT_MODE_RE.exec(line)?.[1])
        .find(Boolean);
    },
    { clock },
  );

export async function checkNewConversation(
  stage: Stage,
  check: Check,
  lane: LaunchedLane,
): Promise<void> {
  const mode = await resumeContextMode(stage, lane);
  check(
    "repair: a clean checkpoint resumes in a new conversation",
    mode === "fresh_clean_checkpoint",
    mode,
  );
}

export async function checkNativeRoute(
  stage: Stage,
  check: Check,
  lane: LaunchedLane,
): Promise<void> {
  const { account, route } = await laneRecord(stage, lane);
  check(
    "failover: an unpinned launch returns to the cleared native route",
    account === "primary" && route === "claude",
    { account, route },
  );
}

async function failOver(
  stage: Stage,
  check: Check,
  milestone: string,
): Promise<void> {
  const issue = await fileIssue(stage, {
    title: "Fail over to the route of a configured provider",
    milestone,
    file: TARGETS.review,
  });
  await waitForReady(stage, issue);
  const refusal = await launchRefusal(stage, issue, { route: "primary" });
  check(
    "failover: a launch pinned to the native routes is refused",
    refusal.includes(
      'all configured routes are exhausted (requested "primary")',
    ),
    refusal,
  );
  const lane = await launch(stage, issue, {
    after: "idle",
    account: "routed",
    pinned: false,
  });
  await withLane(stage, lane, async () => {
    await laneCapability(stage, lane, "live");
    const record = await laneRecord(stage, lane);
    check(
      "failover: an unpinned launch runs on the provider's route",
      record.account === "routed" && record.route === PROVIDER_ROUTE.route,
      record,
    );
  });
  await waitForLane(stage, lane, "exited");
  await dropIssue(stage, issue);
}

/** Exhausts the only native route while a provider route can take over, then restores both. */
export async function failOverWhileExhausted(
  stage: Stage,
  check: Check,
  milestone: string,
): Promise<void> {
  const { route, provider, model, effort } = PROVIDER_ROUTE;
  const target = ["implementer", "--route", route];
  const entry = ["--provider", provider, "--model", model, "--effort", effort];

  const clear = () =>
    stage.foreman(
      ["capacity-clear", "--route", "claude", "--founder"],
      RESTORING,
    );

  const changeRoute = async (args: readonly string[], isListed: boolean) => {
    await stage.privileged(["roles", ...args]);
    const shown = await stage.foreman(["roles", "show"]);
    check(
      `failover: roles ${isListed ? "set adds" : "unset removes"} the route`,
      listsProviderRoute(shown) === isListed,
      shown,
    );
  };

  await stage.withProviders(async () => {
    await changeRoute(["set", ...target, ...entry], true);
    const cleared = await withRestored(async () => {
      const mark = ["--reason", "synthetic", "--retry-after-secs", "3600"];
      await stage.foreman(["route-exhaust", "--route", "claude", ...mark]);
      await failOver(stage, check, milestone);

      return clear();
    }, [clear]);
    check(
      "failover: the founder clears the exhausted native route",
      cleared.cleared === true && cleared.cleared_count === 1,
      cleared,
    );
    await changeRoute(["unset", ...target], false);
  });
}
