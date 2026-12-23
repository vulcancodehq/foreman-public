import type { Actor } from "./identities.ts";
import {
  notFound,
  HttpError,
  type Comment,
  type Issue,
  type Milestone,
  type RepositoryEvent,
  type Sequence,
} from "./model.ts";
import { issueJson } from "./rest-json.ts";

export interface IssueDraft {
  title: string;
  body: string;
  labels: readonly string[];
  milestone: number | null;
  type: string | null;
}

export type IssuePatch = Partial<
  Pick<Issue, "title" | "body" | "state" | "stateReason" | "type"> & {
    labels: readonly string[];
    milestone: number | null;
  }
>;

export type Relation = "blockedBy" | "subIssues";

type Emit = (event: RepositoryEvent) => void;

/** Holds the issues of one repository and announces each change. */
export class IssueTracker {
  readonly repo: string;
  readonly #issues = new Map<number, Issue>();
  readonly #milestones: Milestone[] = [];
  readonly #sequence: Sequence;
  readonly #emit: Emit;

  constructor(repo: string, sequence: Sequence, emit: Emit) {
    this.repo = repo;
    this.#sequence = sequence;
    this.#emit = emit;
  }

  all(): Issue[] {
    return [...this.#issues.values()];
  }

  find(number: number): Issue | undefined {
    return this.#issues.get(number);
  }

  get(number: number): Issue {
    const issue = this.#issues.get(number);
    if (!issue) throw notFound();

    return issue;
  }

  byNodeId(id: unknown): Issue | undefined {
    return this.all().find(({ nodeId }) => nodeId === id);
  }

  milestones(): readonly Milestone[] {
    return this.#milestones;
  }

  createMilestone(title: string): Milestone {
    const number = this.#milestones.length + 1;
    const milestone: Milestone = { number, title, state: "open" };
    this.#milestones.push(milestone);

    return milestone;
  }

  #milestone(number: number | null): Milestone | null {
    if (number === null) return null;
    const milestone = this.#milestones.find((entry) => entry.number === number);
    if (!milestone) throw new HttpError(422, "Validation Failed");

    return milestone;
  }

  create(draft: IssueDraft, author: Actor): Issue {
    if (draft.title.trim() === "")
      throw new HttpError(422, "Validation Failed");
    const milestone = this.#milestone(draft.milestone);
    const number = this.#sequence.number();
    const createdAt = this.#sequence.timestamp();
    const issue: Issue = {
      number,
      nodeId: `I_${String(number)}`,
      title: draft.title,
      body: draft.body,
      state: "open",
      stateReason: null,
      author,
      labels: [...draft.labels],
      type: draft.type,
      milestone,
      comments: [],
      parent: null,
      subIssues: [],
      blockedBy: [],
      duplicateOf: null,
      createdAt,
      updatedAt: createdAt,
    };
    this.#issues.set(number, issue);
    this.#announce("opened", issue, author);

    return issue;
  }

  update(number: number, patch: IssuePatch, actor: Actor): Issue {
    const issue = this.get(number);
    const { labels, milestone, ...fields } = patch;
    const previous = issue.state;
    Object.assign(issue, fields);
    if (labels !== undefined) issue.labels = [...labels];
    if (milestone !== undefined) issue.milestone = this.#milestone(milestone);
    if (issue.state === "open") issue.stateReason = null;
    else if (previous === "open") issue.stateReason ??= "completed";
    const moved = issue.state === "open" ? "reopened" : "closed";
    this.#announce(issue.state === previous ? "edited" : moved, issue, actor);

    return issue;
  }

  label(number: number, names: readonly string[], actor: Actor): Issue {
    const issue = this.get(number);
    issue.labels = [...new Set([...issue.labels, ...names])];
    this.#announce("labeled", issue, actor);

    return issue;
  }

  unlabel(number: number, name: string, actor: Actor): Issue {
    const issue = this.get(number);
    const kept = issue.labels.filter(
      (label) => label.toLowerCase() !== name.toLowerCase(),
    );
    if (kept.length === issue.labels.length)
      throw new HttpError(404, "Label does not exist");
    issue.labels = kept;
    this.#announce("unlabeled", issue, actor);

    return issue;
  }

  comment(number: number, body: string, author: Actor): Comment {
    const issue = this.get(number);
    const comment: Comment = {
      id: this.#sequence.id(),
      body,
      author,
      createdAt: this.#sequence.timestamp(),
    };
    issue.comments.push(comment);
    issue.updatedAt = comment.createdAt;
    this.#emit({
      event: "issue_comment",
      action: "created",
      sender: author,
      fields: { issue: issueJson(this.repo, issue) },
    });

    return comment;
  }

  relate(relation: Relation, owner: Issue, target: Issue): void {
    if (owner === target || owner[relation].includes(target.number))
      throw new HttpError(422, "Validation Failed");
    owner[relation].push(target.number);
    if (relation === "subIssues") target.parent = owner.number;
    owner.updatedAt = this.#sequence.timestamp();
  }

  unblock(issue: Issue, blocker: Issue): void {
    issue.blockedBy = issue.blockedBy.filter((n) => n !== blocker.number);
    issue.updatedAt = this.#sequence.timestamp();
  }

  #announce(action: string, issue: Issue, sender: Actor): void {
    issue.updatedAt = this.#sequence.timestamp();
    this.#emit({
      event: "issues",
      action,
      sender,
      fields: { issue: issueJson(this.repo, issue) },
    });
  }
}
