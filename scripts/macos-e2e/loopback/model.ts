import type { Actor } from "./identities.ts";

export class HttpError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export const DEFAULT_BRANCH = "main";

export const notFound = () => new HttpError(404, "Not Found");

export interface Comment {
  id: number;
  body: string;
  author: Actor;
  createdAt: string;
  inReplyTo?: number;
  reviewId?: number;
  path?: string;
  line?: number;
}

export interface Milestone {
  number: number;
  title: string;
  state: "open" | "closed";
}

/** The fields that GitHub shares between issues and pull requests. */
interface Numbered {
  number: number;
  nodeId: string;
  title: string;
  body: string;
  state: "open" | "closed";
  author: Actor;
  labels: string[];
  comments: Comment[];
  createdAt: string;
  updatedAt: string;
}

export interface Issue extends Numbered {
  stateReason: "completed" | "not_planned" | "duplicate" | null;
  type: string | null;
  milestone: Milestone | null;
  parent: number | null;
  subIssues: number[];
  blockedBy: number[];
  duplicateOf: number | null;
}

export type ReviewState =
  "APPROVED" | "CHANGES_REQUESTED" | "COMMENTED" | "DISMISSED";

export interface Review {
  id: number;
  author: Actor;
  state: ReviewState;
  body: string;
  commitId: string;
  submittedAt: string;
}

export interface AutoMerge {
  enabledBy: Actor;
  enabledAt: string;
}

export interface ArmingEvent {
  kind: "AutoMergeEnabledEvent" | "AutoMergeDisabledEvent";
  actor: Actor;
  createdAt: string;
}

export interface Pull extends Numbered {
  draft: boolean;
  headRef: string;
  headSha: string;
  baseRef: string;
  /** GitHub stores this when the pull request opens and refreshes it only on a push or a base change. */
  baseSha: string;
  mergedAt: string | null;
  mergeSha: string | null;
  autoMerge: AutoMerge | null;
  armingEvents: ArmingEvent[];
  reviews: Review[];
  reviewComments: Comment[];
}

export interface CheckOutput {
  title: string | null;
  summary: string | null;
  text: string | null;
}

export interface CheckRun {
  id: number;
  name: string;
  headSha: string;
  externalId: string;
  status: string;
  conclusion: string | null;
  startedAt: string;
  completedAt: string | null;
  actor: Actor;
  output: CheckOutput;
}

/** Names one webhook and holds the fields that differ between events. */
export interface RepositoryEvent {
  event: string;
  action?: string;
  sender: Actor;
  fields: Record<string, unknown>;
}

const CLOSING_RE = /\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+#(\d+)/gi;

export const closingReferences = (body: string) => [
  ...new Set([...body.matchAll(CLOSING_RE)].map(([, issue]) => Number(issue))),
];

/** Issues numbers and timestamps in the forms that GitHub uses. */
export class Sequence {
  readonly #now: () => Date;
  #id = 100;
  #number = 0;

  constructor(now: () => Date) {
    this.#now = now;
  }

  timestamp(): string {
    return this.#now()
      .toISOString()
      .replace(/\.\d+Z$/, "Z");
  }

  id(): number {
    this.#id += 1;

    return this.#id;
  }

  /** Issues and pull requests share one sequence. */
  number(): number {
    this.#number += 1;

    return this.#number;
  }
}
