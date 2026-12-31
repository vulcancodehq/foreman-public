import type { BareRepository } from "./bare-repository.ts";
import { passes, type CheckRuns } from "./checks.ts";
import type { Actor } from "./identities.ts";
import type { IssueTracker } from "./issues.ts";
import {
  HttpError,
  closingReferences,
  notFound,
  type Comment,
  type Pull,
  type RepositoryEvent,
  type Review,
  type ReviewState,
  type Sequence,
} from "./model.ts";
import { pullJson, reviewJson, type MergeState } from "./rest-json.ts";

/** What the fixture's branch protection demands before a pull request may merge. */
export interface Protection {
  requiredChecks: readonly string[];
}

export interface PullDraft {
  title: string;
  body: string;
  head: string;
  base: string;
  draft: boolean;
}

export type PullPatch = Partial<
  Pick<Pull, "title" | "body" | "state" | "draft"> & { base: string }
>;

export interface ReviewDraft {
  event: string;
  body: string;
  commitId: string;
  comments: readonly { path: string; line: number; body: string }[];
}

const REVIEW_STATES = new Map<string, ReviewState>([
  ["APPROVE", "APPROVED"],
  ["REQUEST_CHANGES", "CHANGES_REQUESTED"],
  ["COMMENT", "COMMENTED"],
]);

const UNKNOWN_MERGE: MergeState = { mergeable: "UNKNOWN", status: "UNKNOWN" };

const refOf = (branch: string) => `refs/heads/${branch}`;

/** The refusals that GitHub answers with the type UNPROCESSABLE. */
export class Unprocessable extends Error {}

interface Dependencies {
  repo: string;
  git: BareRepository;
  issues: IssueTracker;
  checks: CheckRuns;
  sequence: Sequence;
  protection: Protection;
  emit: (event: RepositoryEvent) => void;
}

/**
 * The fixture allows one merge method, which GraphQL and REST spell differently. GitHub's default,
 * a merge commit, is not it.
 */
export function requireSquash(method: unknown, spelling: string): void {
  if (method !== spelling)
    throw new Unprocessable("Only squash merges are allowed");
}

/** Holds the pull requests and merges them in the bare repository. */
export class PullRequests {
  readonly #pulls = new Map<number, Pull>();
  readonly #deps: Dependencies;

  constructor(deps: Dependencies) {
    this.#deps = deps;
  }

  all(): Pull[] {
    return [...this.#pulls.values()];
  }

  find(number: number): Pull | undefined {
    return this.#pulls.get(number);
  }

  get(number: number): Pull {
    const pull = this.#pulls.get(number);
    if (!pull) throw notFound();

    return pull;
  }

  byNodeId(id: unknown): Pull | undefined {
    return this.all().find(({ nodeId }) => nodeId === id);
  }

  async #tip(branch: string): Promise<string> {
    const tip = await this.#deps.git.resolve(refOf(branch));
    if (tip === null) throw new HttpError(422, `Unknown branch ${branch}`);

    return tip;
  }

  async create(draft: PullDraft, author: Actor): Promise<Pull> {
    const { git, sequence } = this.#deps;
    const { head, base, ...fields } = draft;
    const [headSha, baseSha] = [await this.#tip(head), await this.#tip(base)];
    if (await git.isAncestor(headSha, baseSha))
      throw new HttpError(422, `No commits between ${base} and ${head}`);
    if (
      this.all().some((pull) => pull.state === "open" && pull.headRef === head)
    )
      throw new HttpError(422, `A pull request already exists for ${head}`);
    const number = sequence.number();
    const createdAt = sequence.timestamp();
    const pull: Pull = {
      ...fields,
      number,
      nodeId: `PR_${String(number)}`,
      state: "open",
      author,
      labels: [],
      comments: [],
      headRef: head,
      headSha,
      baseRef: base,
      baseSha,
      mergedAt: null,
      mergeSha: null,
      autoMerge: null,
      armingEvents: [],
      reviews: [],
      reviewComments: [],
      createdAt,
      updatedAt: createdAt,
    };
    this.#pulls.set(number, pull);
    await this.#publishHead(number, headSha);
    const merge = await this.mergeState(pull);
    this.#announce(["opened", merge], pull, author);

    return pull;
  }

  async #publishHead(number: number, headSha: string): Promise<void> {
    const { git } = this.#deps;
    const ref = `refs/pull/${String(number)}/head`;
    await git.updateRef(ref, headSha, await git.resolve(ref));
  }

  async update(number: number, patch: PullPatch, actor: Actor): Promise<Pull> {
    const pull = this.get(number);
    const { base, state = pull.state, ...fields } = patch;
    if (pull.mergedAt !== null && state === "open")
      throw new HttpError(422, "A merged pull request cannot be reopened");
    const rebased =
      base === undefined
        ? {}
        : { baseSha: await this.#tip(base), baseRef: base };
    const next = { ...fields, ...rebased, state };
    const merge = await this.mergeState({ ...pull, ...next });
    const transition = state === "closed" ? "closed" : "reopened";
    const action = state === pull.state ? "edited" : transition;
    const changes = { base: { ref: { from: pull.baseRef } } };
    const extra = action === "edited" && base !== undefined ? { changes } : {};
    Object.assign(pull, next);
    if (action === "closed") this.#disarm(pull, actor);
    this.#announce([action, merge], pull, actor, extra);
    await this.settle();

    return pull;
  }

  /** Follows a push to a branch. GitHub refreshes the stored base commit at this point. */
  async headMoved(branch: string, after: string, actor: Actor): Promise<void> {
    for (const pull of this.all()) {
      if (pull.state !== "open" || pull.headRef !== branch) continue;
      const extra = { before: pull.headSha, after };
      const next = { headSha: after, baseSha: await this.#tip(pull.baseRef) };
      await this.#publishHead(pull.number, after);
      const merge = await this.mergeState({ ...pull, ...next });
      Object.assign(pull, next);
      this.#announce(["synchronize", merge], pull, actor, extra);
    }
  }

  async review(
    number: number,
    { event, body, commitId, comments }: ReviewDraft,
    author: Actor,
  ): Promise<Review> {
    const { sequence } = this.#deps;
    const pull = this.get(number);
    const state = REVIEW_STATES.get(event);
    if (!state || (commitId !== pull.headSha && state !== "COMMENTED"))
      throw new HttpError(422, "The review does not match the pull request");
    if (author === pull.author && state !== "COMMENTED")
      throw new HttpError(422, "Can not review your own pull request");
    const submittedAt = sequence.timestamp();
    const review: Review = {
      id: sequence.id(),
      author,
      state,
      body,
      commitId,
      submittedAt,
    };
    const reviews = [...pull.reviews, review];
    const merge = await this.mergeState({ ...pull, reviews });
    pull.reviews = reviews;
    for (const comment of comments)
      pull.reviewComments.push({
        ...comment,
        id: sequence.id(),
        author,
        createdAt: submittedAt,
        reviewId: review.id,
      });
    this.#announceReview(["submitted", merge], pull, review);
    await this.settle();

    return review;
  }

  async changeReview(
    [number, id]: readonly [number, number],
    change: Partial<Pick<Review, "body" | "state">>,
    actor: Actor,
  ): Promise<Review> {
    const pull = this.get(number);
    const review = pull.reviews.find((entry) => entry.id === id);
    if (!review || review.author !== actor) throw notFound();
    const reviews = pull.reviews.map((entry) =>
      entry === review ? { ...entry, ...change } : entry,
    );
    const merge = await this.mergeState({ ...pull, reviews });
    Object.assign(review, change);
    const action = change.state === "DISMISSED" ? "dismissed" : "edited";
    this.#announceReview([action, merge], pull, review);

    return review;
  }

  reply(
    [number, parent]: readonly [number, number],
    body: string,
    author: Actor,
  ): Comment {
    const pull = this.get(number);
    const opened = pull.reviewComments.find(({ id }) => id === parent);
    if (!opened) throw notFound();
    const { sequence } = this.#deps;
    const comment: Comment = {
      id: sequence.id(),
      body,
      author,
      createdAt: sequence.timestamp(),
      inReplyTo: opened.id,
      reviewId: opened.reviewId,
      path: opened.path,
      line: opened.line,
    };
    pull.reviewComments.push(comment);

    return comment;
  }

  comment(number: number, body: string, author: Actor): Comment {
    const pull = this.get(number);
    const { sequence } = this.#deps;
    const createdAt = sequence.timestamp();
    const comment = { id: sequence.id(), body, author, createdAt };
    pull.comments.push(comment);
    pull.updatedAt = createdAt;

    return comment;
  }

  /** The last review of each author that approves or requests changes decides. */
  #isApproved({ reviews, headSha }: Pull): boolean {
    const decisive = new Map(
      reviews
        .filter(({ state }) => state !== "COMMENTED")
        .map((review) => [review.author.id, review]),
    );
    const last = [...decisive.values()];

    return (
      last.some((r) => r.state === "APPROVED" && r.commitId === headSha) &&
      last.every(({ state }) => state !== "CHANGES_REQUESTED")
    );
  }

  async mergeState(pull: Pull): Promise<MergeState> {
    if (pull.state !== "open") return UNKNOWN_MERGE;
    const { git, checks, protection } = this.#deps;
    const tip = await this.#tip(pull.baseRef);
    if ((await git.mergeTree(tip, pull.headSha)) === null)
      return { mergeable: "CONFLICTING", status: "DIRTY" };
    const mergeable = "MERGEABLE";
    if (pull.draft) return { mergeable, status: "DRAFT" };
    const runs = checks.latest(pull.headSha);
    const required = protection.requiredChecks.every((name) =>
      checks.satisfies(pull.headSha, name),
    );
    if (!required || !this.#isApproved(pull))
      return { mergeable, status: "BLOCKED" };

    return { mergeable, status: runs.every(passes) ? "CLEAN" : "UNSTABLE" };
  }

  #assertHead(pull: Pull, expectedHead: unknown): void {
    if (pull.state !== "open")
      throw new Unprocessable("Pull request is not open");
    if (expectedHead !== undefined && expectedHead !== pull.headSha)
      throw new Unprocessable("Head sha didn't match expectedHeadOid");
  }

  async enableAutoMerge(
    pull: Pull,
    expectedHead: unknown,
    actor: Actor,
  ): Promise<Pull> {
    this.#assertHead(pull, expectedHead);
    const merge = await this.mergeState(pull);
    if (merge.status !== "BLOCKED")
      throw new Unprocessable(
        `Pull request Pull request is in ${merge.status.toLowerCase()} status`,
      );
    const enabledAt = this.#deps.sequence.timestamp();
    pull.autoMerge = { enabledBy: actor, enabledAt };
    pull.armingEvents.push({
      kind: "AutoMergeEnabledEvent",
      actor,
      createdAt: enabledAt,
    });
    this.#announce(["auto_merge_enabled", merge], pull, actor);

    return pull;
  }

  #disarm(pull: Pull, actor: Actor): boolean {
    if (pull.autoMerge === null) return false;
    pull.autoMerge = null;
    pull.armingEvents.push({
      kind: "AutoMergeDisabledEvent",
      actor,
      createdAt: this.#deps.sequence.timestamp(),
    });

    return true;
  }

  async disableAutoMerge(pull: Pull, actor: Actor): Promise<Pull> {
    const merge = await this.mergeState(pull);
    if (!this.#disarm(pull, actor))
      throw new Unprocessable("Can't disable auto-merge for this pull request");
    this.#announce(["auto_merge_disabled", merge], pull, actor);

    return pull;
  }

  async merge(pull: Pull, expectedHead: unknown, actor: Actor): Promise<Pull> {
    this.#assertHead(pull, expectedHead);
    const { status } = await this.mergeState(pull);
    if (status !== "CLEAN" && status !== "UNSTABLE")
      throw new Unprocessable("Pull Request is not mergeable");
    await this.#squash(pull, actor);
    await this.settle();

    return pull;
  }

  async #squash(pull: Pull, actor: Actor): Promise<void> {
    const { git, issues, sequence, emit, repo } = this.#deps;
    const before = await this.#tip(pull.baseRef);
    const tree = await git.mergeTree(before, pull.headSha);
    if (tree === null) throw new Unprocessable("Merge conflict");
    const message = `${pull.title} (#${String(pull.number)})\n\n${pull.body}\n`;
    const after = await git.commitTree(tree, [before], message);
    if (!(await git.updateRef(refOf(pull.baseRef), after, before)))
      throw new Unprocessable("Base branch was modified");
    pull.state = "closed";
    pull.mergedAt = sequence.timestamp();
    pull.mergeSha = after;
    pull.autoMerge = null;
    this.#announce(["closed", UNKNOWN_MERGE], pull, actor);
    emit(pushEvent(repo, { ref: refOf(pull.baseRef), before, after }, actor));
    for (const number of closingReferences(pull.body))
      if (issues.find(number)?.state === "open")
        issues.update(number, { state: "closed" }, actor);
  }

  /** Merges every armed pull request whose requirements are now met. */
  async settle(): Promise<void> {
    for (const pull of this.all()) {
      if (pull.state !== "open" || pull.autoMerge === null) continue;
      const { status } = await this.mergeState(pull);
      if (status === "CLEAN" || status === "UNSTABLE")
        await this.#squash(pull, pull.autoMerge.enabledBy);
    }
  }

  #announce(
    [action, merge]: readonly [string, MergeState],
    pull: Pull,
    ...[sender, extra = {}]: [Actor, Record<string, unknown>?]
  ): void {
    pull.updatedAt = this.#deps.sequence.timestamp();
    this.#deps.emit({
      event: "pull_request",
      action,
      sender,
      fields: {
        number: pull.number,
        pull_request: pullJson(this.#deps.repo, pull, merge),
        ...extra,
      },
    });
  }

  #announceReview(
    [action, merge]: readonly [string, MergeState],
    pull: Pull,
    review: Review,
  ): void {
    const { repo, sequence, emit } = this.#deps;
    pull.updatedAt = sequence.timestamp();
    emit({
      event: "pull_request_review",
      action,
      sender: review.author,
      fields: {
        review: reviewJson(repo, pull, review),
        pull_request: pullJson(repo, pull, merge),
      },
    });
  }
}

export const pushEvent = (
  repo: string,
  { ref, before, after }: { ref: string; before: string; after: string },
  sender: Actor,
): RepositoryEvent => ({
  event: "push",
  sender,
  fields: {
    ref,
    before,
    after,
    forced: false,
    deleted: false,
    compare: `https://github.com/${repo}/compare/${before}...${after}`,
  },
});
