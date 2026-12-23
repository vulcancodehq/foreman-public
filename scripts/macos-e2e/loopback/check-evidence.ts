import { isRecord } from "../../distribution/json.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import { PublicFailure } from "../lib/failure.ts";
import { CI_CHECK, PR_CHECK, REQUIRED_CHECKS } from "./fixture-repository.ts";
import { CI_ACTOR, appActorOf, type Actor } from "./identities.ts";
import { settled } from "./lane-steps.ts";
import type { CheckRun } from "./model.ts";
import type { Stage } from "./stage.ts";

const [REVIEW_CHECK = ""] = REQUIRED_CHECKS;
export const CLASSIFICATION = "Visual QA classification";
export const GATE = "Visual QA";

/** The App whose check counts as evidence. A run of the same name by another App does not. */
const PUBLISHERS: ReadonlyMap<string, Actor> = new Map([
  [CI_CHECK, CI_ACTOR],
  [CLASSIFICATION, appActorOf("control")],
  [GATE, appActorOf("qa")],
  [PR_CHECK, appActorOf("control")],
  [REVIEW_CHECK, appActorOf("reviewer")],
]);

/** Conclusions that no later publication of the scenario replaces with a success. */
const FINAL = new Set(["failure", "neutral", "skipped", "timed_out"]);

const MARKERS = {
  classification: "foreman-visual-attest:v1",
  gate: "pair-qa-gate:v1",
} as const;

/** The newest run of a check that its own App published for exactly this commit. */
export function checkNamed(
  { github }: Pick<Stage, "github">,
  sha: string,
  name: string,
): CheckRun | undefined {
  const publisher = PUBLISHERS.get(name);

  return github.product.checks
    .latest(sha)
    .find((run) => run.name === name && run.actor === publisher);
}

/**
 * Whether a check proves its work. Branch protection also accepts `neutral` and `skipped`, which
 * would hide a check that never ran.
 */
export const succeeded = ({ status, conclusion }: CheckRun) =>
  status === "completed" && conclusion === "success";

export const passedCheck = (
  stage: Pick<Stage, "github">,
  sha: string,
  name: string,
): Promise<CheckRun> =>
  settled(`${name} to succeed`, () => {
    const run = checkNamed(stage, sha, name);
    if (run && FINAL.has(run.conclusion ?? ""))
      throw new PublicFailure(`${name} did not succeed on a fixture commit`);

    return run && succeeded(run) && run;
  });

/** The JSON that Foreman embeds in the text of a check after its marker. */
export function checkPayload(
  run: CheckRun | undefined,
  marker: keyof typeof MARKERS,
): Fields | undefined {
  const [, embedded] =
    run?.output.text?.split(`<!-- ${MARKERS[marker]} -->\n`) ?? [];
  const [line = "null"] = (embedded ?? "").split("\n").filter(Boolean);
  const payload: unknown = JSON.parse(line);

  return isRecord(payload) ? payload : undefined;
}

/**
 * Waits for the control App to classify a head at `base`. `foremand` publishes both of these
 * classifications as a success, and only an unknown one as neutral.
 */
export const classified = (
  stage: Pick<Stage, "github">,
  { headSha }: { headSha: string },
  { base, as }: { base: string; as: "ui" | "non-ui" },
): Promise<Fields> =>
  settled(`the ${as} classification`, () => {
    const run = checkNamed(stage, headSha, CLASSIFICATION);
    const payload = checkPayload(run, "classification");
    const isAsked = payload?.base_sha === base && payload.classification === as;
    if (!isAsked || run?.status !== "completed") return false;
    if (!succeeded(run) || payload.head_sha !== headSha)
      throw new PublicFailure(`The ${as} classification proves nothing`);

    return payload;
  });

/** Judges every publication, so a success or a delegation counts even after it was replaced. */
export const neverCovered = (history: readonly CheckRun[]) =>
  history.every(
    (run) =>
      (run.name !== GATE || run.conclusion !== "success") &&
      (run.name !== CLASSIFICATION ||
        checkPayload(run, "classification")?.delegation === undefined),
  );
