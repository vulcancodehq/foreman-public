import type { Actor } from "./identities.ts";
import {
  HttpError,
  notFound,
  type CheckOutput,
  type CheckRun,
  type RepositoryEvent,
  type Sequence,
} from "./model.ts";
import { checkJson } from "./rest-json.ts";

const CONCLUSIONS = [
  "action_required",
  "cancelled",
  "failure",
  "neutral",
  "skipped",
  "stale",
  "success",
  "timed_out",
];

/** Conclusions that satisfy a required check. */
const PASSING = new Set(["neutral", "skipped", "success"]);

export type CheckPatch = Partial<
  Pick<CheckRun, "name" | "externalId" | "status" | "conclusion"> & {
    output: Partial<CheckOutput>;
  }
>;

export const passes = ({ status, conclusion }: CheckRun) =>
  status === "completed" && PASSING.has(conclusion ?? "");

/** Returns the patched run, and throws before anything changes when it is not valid. */
function patched(run: CheckRun, patch: CheckPatch, now: string): CheckRun {
  const status = patch.conclusion ? "completed" : (patch.status ?? run.status);
  const next: CheckRun = {
    ...run,
    ...patch,
    status,
    completedAt: status === "completed" ? now : null,
    output: Object.freeze({ ...run.output, ...patch.output }),
  };
  if ((status === "completed") !== (next.conclusion !== null))
    throw new HttpError(422, "A completed check needs one conclusion");
  if (next.conclusion !== null && !CONCLUSIONS.includes(next.conclusion))
    throw new HttpError(422, "Invalid conclusion");

  return Object.freeze(next);
}

/** Holds check runs as immutable publications. Only the App that created a run may change it. */
export class CheckRuns {
  readonly #runs = new Map<number, CheckRun>();
  readonly #published: CheckRun[] = [];
  /** The suites of runs that another suite of the same App published, by run. */
  readonly #suites = new Map<number, string>();
  readonly #waived = new Set<string>();
  readonly #sequence: Sequence;
  readonly #emit: (event: RepositoryEvent) => void;

  constructor(sequence: Sequence, emit: (event: RepositoryEvent) => void) {
    this.#sequence = sequence;
    this.#emit = emit;
  }

  create(headSha: string, patch: CheckPatch, actor: Actor): CheckRun {
    if (!patch.name) throw new HttpError(422, "A check needs a name");
    const startedAt = this.#sequence.timestamp();
    const run = patched(
      {
        id: this.#sequence.id(),
        name: patch.name,
        headSha,
        externalId: "",
        status: "queued",
        conclusion: null,
        startedAt,
        completedAt: null,
        actor,
        output: { title: null, summary: null, text: null },
      },
      patch,
      startedAt,
    );
    this.#announce("created", run);

    return this.#publish(run);
  }

  /** Publishes a completed run in a new check suite, as a second workflow run on a commit does. */
  rerun(
    headSha: string,
    patch: Pick<CheckRun, "name" | "conclusion">,
    actor: Actor,
  ): CheckRun {
    const run = this.create(headSha, patch, actor);
    this.#suites.set(run.id, `rerun ${String(run.id)}`);

    return run;
  }

  update(id: number, patch: CheckPatch, actor: Actor): CheckRun {
    const run = this.#runs.get(id);
    if (!run) throw notFound();
    if (run.actor !== actor)
      throw new HttpError(403, "Invalid app_id for this check run");

    return this.#publish(patched(run, patch, this.#sequence.timestamp()));
  }

  #publish(run: CheckRun): CheckRun {
    this.#runs.set(run.id, run);
    this.#published.push(run);
    if (run.status === "completed") this.#announce("completed", run);

    return run;
  }

  /** Every accepted publication for a commit, oldest first, also those that were replaced. */
  history(sha: string): CheckRun[] {
    return this.#published.filter(({ headSha }) => headSha === sha);
  }

  all(sha: string): CheckRun[] {
    return [...this.#runs.values()]
      .filter(({ headSha }) => headSha === sha)
      .reverse();
  }

  /** The newest run of each App, check suite and name, as `filter=latest` returns them. */
  latest(sha: string): CheckRun[] {
    const seen = new Set<string>();

    return this.all(sha).filter(({ id, name, actor }) => {
      const suite = this.#suites.get(id) ?? "";
      const key = `${String(actor.id)} ${suite} ${name}`;
      if (seen.has(key)) return false;
      seen.add(key);

      return true;
    });
  }

  /** Lets GitHub call a head clean although a required check never ran on it. */
  waive(sha: string, name: string): void {
    this.#waived.add(`${sha} ${name}`);
  }

  /** Whether branch protection accepts the runs of a required check. */
  satisfies(sha: string, name: string): boolean {
    const named = this.latest(sha).filter((run) => run.name === name);

    return named.length > 0
      ? named.every(passes)
      : this.#waived.has(`${sha} ${name}`);
  }

  #announce(action: string, run: CheckRun): void {
    this.#emit({
      event: "check_run",
      action,
      sender: run.actor,
      fields: { check_run: checkJson(run) },
    });
  }
}
