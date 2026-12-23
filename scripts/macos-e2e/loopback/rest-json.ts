import type { Actor } from "./identities.ts";
import {
  DEFAULT_BRANCH,
  type CheckRun,
  type Comment,
  type Issue,
  type Milestone,
  type Pull,
  type Review,
} from "./model.ts";

const userJson = ({ id, login, type }: Actor) => ({ id, login, type });

const appJson = ({ app }: Actor) =>
  app && { id: app.id, slug: app.slug, name: app.slug };

const labelsJson = (labels: readonly string[]) =>
  labels.map((name) => ({ name }));

export const milestoneJson = ({ number, title, state }: Milestone) => ({
  number,
  title,
  state,
});

export const issueJson = (repo: string, issue: Issue) => ({
  id: issue.number,
  node_id: issue.nodeId,
  number: issue.number,
  html_url: `https://github.com/${repo}/issues/${String(issue.number)}`,
  repository_url: `https://api.github.com/repos/${repo}`,
  title: issue.title,
  body: issue.body,
  state: issue.state,
  state_reason: issue.stateReason,
  user: userJson(issue.author),
  labels: labelsJson(issue.labels),
  milestone: issue.milestone && milestoneJson(issue.milestone),
  type: issue.type === null ? null : { name: issue.type },
  created_at: issue.createdAt,
  updated_at: issue.updatedAt,
});

export const pullUrl = (repo: string, number: number) =>
  `https://github.com/${repo}/pull/${String(number)}`;

export interface MergeState {
  mergeable: "MERGEABLE" | "CONFLICTING" | "UNKNOWN";
  status: "BLOCKED" | "CLEAN" | "DIRTY" | "DRAFT" | "UNKNOWN" | "UNSTABLE";
}

const MERGEABLE = { MERGEABLE: true, CONFLICTING: false, UNKNOWN: null };

export function pullJson(repo: string, pull: Pull, merge: MergeState) {
  const [owner = ""] = repo.split("/");

  const side = (ref: string, sha: string) => ({
    ref,
    sha,
    label: `${owner}:${ref}`,
    repo: { full_name: repo, default_branch: DEFAULT_BRANCH },
  });

  return {
    id: pull.number,
    node_id: pull.nodeId,
    number: pull.number,
    html_url: pullUrl(repo, pull.number),
    title: pull.title,
    body: pull.body,
    state: pull.state,
    draft: pull.draft,
    merged: pull.mergedAt !== null,
    merged_at: pull.mergedAt,
    merge_commit_sha: pull.mergeSha,
    mergeable: MERGEABLE[merge.mergeable],
    mergeable_state: merge.status.toLowerCase(),
    auto_merge: pull.autoMerge && {
      enabled_by: userJson(pull.autoMerge.enabledBy),
      merge_method: "squash",
    },
    user: userJson(pull.author),
    labels: labelsJson(pull.labels),
    head: side(pull.headRef, pull.headSha),
    base: side(pull.baseRef, pull.baseSha),
    created_at: pull.createdAt,
    updated_at: pull.updatedAt,
  };
}

/** GitHub lists a pull request as an issue with a `pull_request` field. */
export const pullAsIssueJson = (repo: string, pull: Pull) => ({
  number: pull.number,
  title: pull.title,
  body: pull.body,
  state: pull.state,
  labels: labelsJson(pull.labels),
  user: userJson(pull.author),
  updated_at: pull.updatedAt,
  pull_request: { html_url: pullUrl(repo, pull.number) },
});

export const reviewJson = (repo: string, pull: Pull, review: Review) => ({
  id: review.id,
  user: userJson(review.author),
  performed_via_github_app: appJson(review.author),
  state: review.state,
  body: review.body,
  commit_id: review.commitId,
  submitted_at: review.submittedAt,
  html_url: `${pullUrl(repo, pull.number)}#pullrequestreview-${String(review.id)}`,
});

export const commentJson = (comment: Comment) => ({
  id: comment.id,
  body: comment.body,
  user: userJson(comment.author),
  created_at: comment.createdAt,
  updated_at: comment.createdAt,
  in_reply_to_id: comment.inReplyTo,
  pull_request_review_id: comment.reviewId,
  path: comment.path,
  line: comment.line,
});

export const checkJson = (run: CheckRun) => ({
  id: run.id,
  name: run.name,
  head_sha: run.headSha,
  external_id: run.externalId,
  status: run.status,
  conclusion: run.conclusion,
  started_at: run.startedAt,
  completed_at: run.completedAt,
  app: appJson(run.actor),
  output: run.output,
  pull_requests: [],
});
