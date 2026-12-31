import {
  BareRepository,
  type ChangedFile,
  type FileChange,
} from "./bare-repository.ts";
import { CheckRuns, type CheckPatch } from "./checks.ts";
import type { Actor } from "./identities.ts";
import { IssueTracker } from "./issues.ts";
import {
  HttpError,
  type CheckRun,
  type Pull,
  type RepositoryEvent,
  type Sequence,
} from "./model.ts";
import { PullRequests, pushEvent, type Protection } from "./pulls.ts";

export interface RepositoryOptions {
  repo: string;
  path: string;
  isPrivate: boolean;
  protection: Protection;
  labels?: readonly string[];
  pinnedIssues?: readonly number[];
}

/** One GitHub repository: its tracker state in memory and its Git state on disk. */
export class FakeRepository {
  readonly repo: string;
  readonly isPrivate: boolean;
  readonly protection: Protection;
  readonly git: BareRepository;
  readonly issues: IssueTracker;
  readonly checks: CheckRuns;
  readonly pulls: PullRequests;
  readonly nodeId: string;
  readonly pinnedIssues: readonly number[];
  readonly #labels: readonly string[];
  readonly #emit: (event: RepositoryEvent) => void;

  constructor(
    {
      repo,
      path,
      isPrivate,
      protection,
      labels = [],
      pinnedIssues = [],
    }: RepositoryOptions,
    sequence: Sequence,
    emit: (event: RepositoryEvent) => void,
  ) {
    this.repo = repo;
    this.isPrivate = isPrivate;
    this.protection = protection;
    this.pinnedIssues = pinnedIssues;
    this.#labels = labels;
    this.nodeId = `R_${repo.replace("/", "_")}`;
    this.#emit = emit;
    this.git = new BareRepository(path);
    this.issues = new IssueTracker(repo, sequence, emit);
    this.checks = new CheckRuns(sequence, emit);
    this.pulls = new PullRequests({
      repo,
      git: this.git,
      issues: this.issues,
      checks: this.checks,
      sequence,
      protection,
      emit,
    });
  }

  labels(): readonly string[] {
    return [
      ...new Set([
        ...this.#labels,
        ...this.issues.all().flatMap((issue) => issue.labels),
      ]),
    ];
  }

  branch(name: string): Promise<string | null> {
    return this.git.resolve(`refs/heads/${name}`);
  }

  async changedFiles(pull: Pull): Promise<ChangedFile[]> {
    const compared = await this.git.compare(
      `refs/heads/${pull.baseRef}`,
      pull.headSha,
    );

    return compared?.files ?? [];
  }

  async createBranch(name: string, sha: string, actor: Actor): Promise<void> {
    if ((await this.git.resolve(sha)) === null)
      throw new HttpError(422, "Object does not exist");
    if (!(await this.git.updateRef(`refs/heads/${name}`, sha, null)))
      throw new HttpError(422, "Reference already exists");
    this.#pushed(name, ["0".repeat(40), sha], actor);
  }

  /** Moves a branch only from `before`, as the API does without `force`. */
  async moveBranch(
    name: string,
    [before, after]: readonly [string, string],
    actor: Actor,
  ): Promise<void> {
    const forward = await this.git.isAncestor(before, after);
    const ref = `refs/heads/${name}`;
    if (!forward || !(await this.git.updateRef(ref, after, before)))
      throw new HttpError(422, "Update is not a fast forward");
    this.#pushed(name, [before, after], actor);
    await this.pulls.headMoved(name, after, actor);
    await this.pulls.settle();
  }

  async commit(
    branch: string,
    change: { parent: string; files: readonly FileChange[]; message: string },
    actor: Actor,
  ): Promise<string> {
    const { parent, files, message } = change;
    const after = await this.git.commitFiles(parent, files, message);
    await this.moveBranch(branch, [parent, after], actor);

    return after;
  }

  async createCheck(
    sha: string,
    patch: CheckPatch,
    actor: Actor,
  ): Promise<CheckRun> {
    if ((await this.git.resolve(sha)) === null)
      throw new HttpError(422, "No commit found for SHA");
    const run = this.checks.create(sha, patch, actor);
    await this.pulls.settle();

    return run;
  }

  async updateCheck(
    id: number,
    patch: CheckPatch,
    actor: Actor,
  ): Promise<CheckRun> {
    const run = this.checks.update(id, patch, actor);
    await this.pulls.settle();

    return run;
  }

  #pushed(
    name: string,
    [before, after]: readonly [string, string],
    actor: Actor,
  ): void {
    const ref = `refs/heads/${name}`;
    this.#emit(pushEvent(this.repo, { ref, before, after }, actor));
  }
}
