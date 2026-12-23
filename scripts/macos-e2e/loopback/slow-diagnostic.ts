import { positiveInteger, rows } from "../../packaging/json-fields.ts";
import type { RpcReply } from "../drivers/unix-rpc.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { until } from "../lib/process.ts";
import type { Check } from "../lib/summary.ts";
import type { Pull } from "./model.ts";
import type { Stage } from "./stage.ts";

type Diagnostics = Pick<Stage, "diagnose" | "processGroup" | "isGone">;
type Target = Pick<Pull, "number" | "headSha">;

/** The starts of checks that this suite asked for. The checks of `foremand` carry a run ID. */
async function startsOf(stage: Diagnostics, { number, headSha }: Target) {
  const { result } = await stage.diagnose("diag.watch_events", {});

  return rows({ result }, "result").filter(
    ({ repo, pr, head_sha, run_id, state }) =>
      repo === FIXTURE_REPO &&
      pr === number &&
      head_sha === headSha &&
      !run_id &&
      state === "started",
  );
}

/** Cancels a running diagnostic. It leaves none behind, also when the run is interrupted. */
export async function cancelInFlight(
  stage: Diagnostics,
  check: Check,
  pull: Target,
): Promise<void> {
  const known = new Set((await startsOf(stage, pull)).map(({ id }) => id));
  const job = `e2e-${String(pull.number)}-slow`;

  const cancel = () =>
    stage.diagnose("diag.cancel", {
      job_id: job,
      reason: "Synthetic cancellation in flight",
    });

  // Handled at once, because an interruption rejects the request before anything awaits it.
  const slow = stage
    .diagnose("diag.pr_check", {
      repo: FIXTURE_REPO,
      job_id: job,
      pr: pull.number,
      commit_sha: pull.headSha,
      command: ["node", "-e", "setTimeout(() => {}, 60000)"],
      timeout_secs: 50,
    })
    .then(
      (reply) => ({ reply }),
      (error: unknown) => ({ error }),
    );
  let cancelled: RpcReply | undefined;
  try {
    const started = await until("the slow diagnostic to start", async () =>
      (await startsOf(stage, pull)).find(({ id }) => !known.has(id)),
    );
    const pid = positiveInteger(started, "pid");
    const group = await stage.processGroup(pid);
    cancelled = await cancel();
    const ended = await slow;
    check(
      "cancel: a running check returns a cancelled result",
      cancelled.ok &&
        "reply" in ended &&
        !ended.reply.ok &&
        ended.reply.code === "cancelled",
      { cancelled, ended },
    );
    const gone = await until("the cancelled diagnostic to be gone", () =>
      Promise.resolve(stage.isGone(pid) && stage.isGone(-group)),
    ).catch(() => false);
    check("cancel: the child and its process group give ESRCH", gone);
  } finally {
    if (cancelled?.ok !== true) await cancel().catch(() => null);
    await slow;
  }
}
