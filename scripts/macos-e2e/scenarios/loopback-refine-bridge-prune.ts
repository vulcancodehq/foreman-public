import { mkdirSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { isRecord, jsonRecord } from "../../distribution/json.ts";
import { list, positiveInteger, text } from "../../packaging/json-fields.ts";
import { readScreen, readTerminals } from "../drivers/stub-hc.ts";
import type { RpcReply } from "../drivers/unix-rpc.ts";
import { PublicFailure } from "../lib/failure.ts";
import { git } from "../lib/fixture-git.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { isPrivate } from "../lib/foreman.ts";
import { DIAG_STATE, DRIVERS, FOREMAN, PANE_BRIDGE } from "../lib/layout.ts";
import { sudo, until, type Clock } from "../lib/process.ts";
import { restartSidecars, type Companion } from "../lib/services.ts";
import type { Check } from "../lib/summary.ts";
import { checkNamed } from "../loopback/check-evidence.ts";
import { REQUIRED_CHECKS, TARGETS } from "../loopback/fixture-repository.ts";
import {
  LONG_WAIT_MS,
  dropIssue,
  fileIssue,
  launch,
  waitForLane,
  withLane,
} from "../loopback/lane-steps.ts";
import type { Pull } from "../loopback/model.ts";
import { reviewPull } from "../loopback/pull-steps.ts";
import type { Stage } from "../loopback/stage.ts";

const [REVIEW = ""] = REQUIRED_CHECKS;
const HOLD_MS = 15_000;

const baseTrees = (listing: string): string[] =>
  listing.split("\n").filter((name) => /^[0-9a-f]{40}$/.test(name));

interface Diagnostics {
  headSha: string;
  source: string;
  diagnose: (op: string, params: object) => Promise<RpcReply>;
}

const BASES = join(DIAG_STATE, "git/bases", FIXTURE_REPO);
const DIAGD = {
  restart: () => restartSidecars(["diagd"], false),
  listBases: async () => (await sudo(["/bin/ls", "-A", BASES])).stdout,
};

/** `diagd` prunes before it serves and then each minute, so a first restart keeps that sweep away. */
export async function checkBasePruning(
  check: Check,
  { headSha, source, diagnose }: Diagnostics,
  { restart, listBases } = DIAGD,
): Promise<void> {
  const mirror = join(source, "mirrors", `${FIXTURE_REPO}.git`);
  await restart();
  const commits: string[] = [];
  for (const name of ["first", "second", "third", "fourth"]) {
    const change = ["-p", headSha, "-m", name, `${headSha}^{tree}`];
    const { stdout } = await git(mirror, ["commit-tree", ...change]);
    const sha = stdout.trim();
    await git(mirror, ["update-ref", `refs/heads/${name}`, sha]);
    const target = { commit_sha: sha };
    const origin = { ...target, source_mirror_root: source };
    const imported = await diagnose("diag.sync_mirror", origin);
    const job = { ...target, command: ["/usr/bin/true"] };
    const built = await diagnose("diag.pr_check", job);
    const replies = { imported, built };
    check(`prune: diagd builds ${name}`, imported.ok && built.ok, replies);
    commits.push(sha);
  }
  const full = baseTrees(await listBases());
  const hasAll = commits.every((sha) => full.includes(sha));
  check("prune: diagd holds all four trees", hasAll, full);
  await restart();
  const left = baseTrees(await listBases()).sort();
  const newest = commits.slice(-3).sort();
  check("prune: a restart keeps three", left.join() === newest.join(), left);
}

/** A path of this length leaves room for the sockets of the bridge, which macOS limits to 103 bytes. */
async function withScratch<T>(work: (dir: string) => Promise<T>): Promise<T> {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), "fe-")));
  try {
    return await work(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

export const reader = (handle: string, cursor: number) =>
  ["--handle", handle, "--cursor", String(cursor)] as const;

export function passState(
  { foreman, exitCode }: Pick<Stage, "foreman" | "exitCode">,
  path: string,
) {
  const target = ["--state", path, "--repo", FIXTURE_REPO];

  const command = (verb: string, args: readonly string[]) =>
    ["refine", "pass-state", verb, ...target, ...args] as const;

  return {
    apply: (verb: string, ...args: string[]) => foreman(command(verb, args)),
    isRefused: async (verb: string, ...args: string[]) => {
      const refused = command(verb, args);
      const { action } = await foreman(refused, { allowFailure: true });

      return action === "refused" && (await exitCode(refused)) === 1;
    },
  };
}

type ReaderStage = Pick<Stage, "foreman" | "exitCode" | "withCompanion"> & {
  clock?: Clock;
};

async function streamNotice(
  { foreman, clock }: ReaderStage,
  { stdout, isRunning }: Pick<Companion, "stdout" | "isRunning">,
  after: number,
) {
  const event = ["--kind", "info", "--message", `After ${String(after)}`];
  const emitted = await foreman(["notify", FIXTURE_REPO, ...event]);
  const notice = text(jsonRecord(emitted.notice), "notice_id");

  const printed = () =>
    Promise.resolve(
      stdout()
        .split("\n")
        .slice(0, -1)
        .map((line) => jsonRecord(JSON.parse(line)))
        .find(({ event }) => isRecord(event) && event.notice_id === notice),
    );

  const found = await until("the notice to be streamed", printed, { clock });
  const seq = positiveInteger(found, "seq");
  if (seq <= after || !isRunning())
    throw new PublicFailure("The reader did not stream a later event");

  return { notice, seq };
}

export const checkRefineReader = (stage: ReaderStage, check: Check) =>
  withScratch(async (dir) => {
    const path = join(dir, "pass.json");
    const { apply, isRefused } = passState(stage, path);
    const before = Number((await stage.foreman(["status"])).event_cursor);

    await apply("arm-reader", ...reader("reader-1", before));
    const command = [FOREMAN, "events", FIXTURE_REPO, "--json"];
    command.push("--since", String(before));
    await stage.withCompanion(command, {}, async (events) => {
      const marker = await streamNotice(stage, events, before);
      await apply("reserve", "--issues", "7");
      check(
        "refine: the pass state is private and refuses a second pending reader",
        isPrivate(path) &&
          (await isRefused("arm-reader", ...reader("reader-2", before))),
      );
      const { notice, seq } = await streamNotice(stage, events, marker.seq);
      const state = await apply("consume-reader", ...reader("reader-1", seq));
      check(
        "refine: consuming the event advances the cursor and keeps the reserved issue",
        state.event_cursor === seq &&
          state.pending_reader === null &&
          list(state, "in_progress").join() === "7",
        state,
      );
      check(
        "refine: only a cursor that does not go back arms the next reader",
        (await isRefused("arm-reader", ...reader("reader-2", seq - 1))) &&
          (await apply("arm-reader", ...reader("reader-2", seq))).action ===
            "armed",
      );
      for (const id of [marker.notice, notice])
        await stage.foreman(["notify", "--ack", id]);
    });
  });

export const showsWork = (dir: string, id: string, name = ""): boolean =>
  readTerminals(dir).some(
    (terminal) =>
      terminal.labels.foreman_id?.startsWith(id) === true &&
      terminal.name?.includes(name) === true &&
      readScreen(dir, terminal).includes("\u001B]7501;state=working:"),
  );

async function mirrorSidecars(
  stage: Stage,
  pull: Pull,
  shown: (id: string, name: string) => Promise<unknown>,
): Promise<string> {
  const { number, headSha } = pull;

  const held = (id: string, name: string) =>
    stage.github.exclusively(() => shown(id, name));

  const isReviewing = () =>
    Promise.resolve(
      checkNamed(stage, headSha, REVIEW)?.status === "in_progress",
    );

  const holdReview = async () => {
    await until("the review to start", isReviewing, { intervalMs: 5 });
    await held("review:", `-review-pr${String(number)}-`);
  };

  const [verdict] = await Promise.all([reviewPull(stage, pull), holdReview()]);

  const { assessment_id: id, status } = await until(
    "Visual QA to start",
    async () => (await stage.qaAssessments(number, headSha))[0],
    { intervalMs: 50, timeoutMs: LONG_WAIT_MS },
  );
  if (status !== "running")
    throw new PublicFailure("Visual QA ended before it was mirrored");
  await held(`qa:${String(id)}`, `-qa-pr${String(number)}`);

  return verdict;
}

export const reviewMirrored = (
  stage: Stage,
  check: Check,
  pull: Pull,
): Promise<string> =>
  withScratch(async (dir) => {
    mkdirSync(join(dir, "terminals"));
    const request = { milestone: "v3-panes", file: TARGETS.review };
    const issue = await fileIssue(stage, { title: "Show a lane", ...request });
    const lane = await launch(stage, issue, { after: "idle" });
    const command = [PANE_BRIDGE, "run", "--repo", FIXTURE_REPO];
    command.push("--state-dir", join(dir, "b"), "--parent", "t0");
    command.push(
      "--hc-bin",
      join(DRIVERS, "stub-hc"),
      "--foreman-bin",
      FOREMAN,
    );
    command.push("--sidecar-interval-secs=1", "--reconcile-interval-secs=1");
    const options = { env: { FOREMAN_E2E_HC_DIR: dir } };

    const shown = (id: string, name: string) =>
      until(
        `a pane for ${id.split(":", 1).join()}`,
        () => Promise.resolve(showsWork(dir, id, name)),
        { timeoutMs: HOLD_MS },
      );

    const verdict = await withLane(stage, lane, () =>
      stage.withCompanion(command, options, async ({ isRunning, stop }) => {
        await shown(`lane:${lane.attemptId}`, `-lane-${String(issue.number)}`);
        const seen = await mirrorSidecars(stage, pull, shown);
        const code = isRunning() ? await stop() : "ended early";
        check("panes: the bridge ends with 0", code === 0, code);

        return seen;
      }),
    );
    await waitForLane(stage, lane, "exited");
    await dropIssue(stage, issue);

    return verdict;
  });
