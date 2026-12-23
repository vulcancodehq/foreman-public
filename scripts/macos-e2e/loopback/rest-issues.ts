import { isRecord } from "../../distribution/json.ts";
import type { IssuePatch } from "./issues.ts";
import { HttpError } from "./model.ts";
import type { FakeRepository } from "./repository.ts";
import { commentJson, issueJson, pullAsIssueJson } from "./rest-json.ts";
import {
  byUpdate,
  inState,
  numberOf,
  openOrClosed,
  optional,
  present,
  since,
  textOf,
  type RestRequest,
  type Route,
} from "./rest.ts";

const strings = (value: unknown): string[] => {
  const list: unknown[] = Array.isArray(value) ? value : [];

  return list.map((item) =>
    isRecord(item) ? textOf(item.name) : String(item),
  );
};

function listIssues({ repository, query }: RestRequest) {
  const { issues, pulls, repo } = repository;
  const open = inState(query);

  return [
    ...issues
      .all()
      .filter(open)
      .map((issue) => ({
        updatedAt: issue.updatedAt,
        json: issueJson(repo, issue) as unknown,
      })),
    ...pulls
      .all()
      .filter(open)
      .map((pull) => ({
        updatedAt: pull.updatedAt,
        json: pullAsIssueJson(repo, pull) as unknown,
      })),
  ]
    .filter(since(query, "updatedAt"))
    .sort(byUpdate)
    .map(({ json }) => json);
}

const issuePatch = (body: Record<string, unknown>): IssuePatch =>
  present({
    title: optional(body.title),
    body: body.body === null ? "" : optional(body.body),
    state: body.state === undefined ? undefined : openOrClosed(body.state),
    stateReason:
      body.state_reason === "not_planned" || body.state_reason === "completed"
        ? body.state_reason
        : undefined,
    type: body.type === null ? null : optional(body.type),
    labels: body.labels === undefined ? undefined : strings(body.labels),
    milestone:
      body.milestone === undefined || typeof body.milestone === "number"
        ? body.milestone
        : null,
  });

/** The comments of an issue, or of the pull request with that number. */
const commented = ({ issues, pulls }: FakeRepository, number: number) =>
  issues.find(number) ?? pulls.get(number);

export const ISSUE_ROUTES: readonly Route[] = [
  { method: "GET", path: /^issues$/, handle: listIssues },
  {
    method: "POST",
    path: /^issues$/,
    permission: "issues",
    status: 201,
    handle: ({ repository: { issues, repo }, body, caller }) => {
      const { milestone, type } = body;
      const draft = {
        title: textOf(body.title),
        body: textOf(body.body),
        labels: strings(body.labels),
        milestone: typeof milestone === "number" ? milestone : null,
        type: optional(type) ?? null,
      };

      return issueJson(repo, issues.create(draft, caller.actor));
    },
  },
  {
    method: "GET",
    path: /^issues\/(\d+)$/,
    handle: ({ repository: { issues, repo }, parts: [number] }) =>
      issueJson(repo, issues.get(numberOf(number))),
  },
  {
    method: "PATCH",
    path: /^issues\/(\d+)$/,
    permission: "issues",
    handle: ({ repository: { issues, repo }, parts: [number], body, caller }) =>
      issueJson(
        repo,
        issues.update(numberOf(number), issuePatch(body), caller.actor),
      ),
  },
  {
    method: "POST",
    path: /^issues\/(\d+)\/labels$/,
    permission: "issues",
    handle: ({ repository: { issues }, parts: [number], body, caller }) =>
      issues
        .label(numberOf(number), strings(body.labels), caller.actor)
        .labels.map((name) => ({ name })),
  },
  {
    method: "PUT",
    path: /^issues\/(\d+)\/labels$/,
    permission: "issues",
    handle: ({ repository: { issues }, parts: [number], body, caller }) =>
      issues
        .update(
          numberOf(number),
          { labels: strings(body.labels) },
          caller.actor,
        )
        .labels.map((name) => ({ name })),
  },
  {
    method: "DELETE",
    path: /^issues\/(\d+)\/labels\/([^/]+)$/,
    permission: "issues",
    handle: ({ repository: { issues }, parts: [number, name = ""], caller }) =>
      issues
        .unlabel(numberOf(number), name, caller.actor)
        .labels.map((label) => ({ name: label })),
  },
  {
    method: "GET",
    path: /^issues\/(\d+)\/comments$/,
    handle: ({ repository, parts: [number], query }) =>
      commented(repository, numberOf(number))
        .comments.filter(since(query, "createdAt"))
        .map(commentJson),
  },
  {
    method: "POST",
    path: /^issues\/(\d+)\/comments$/,
    status: 201,
    handle: ({
      repository: { issues, pulls },
      parts: [part],
      body,
      caller,
    }) => {
      const number = numberOf(part);
      const target = issues.find(number) ? issues : pulls;
      const needed = target === issues ? "issues" : "pull_requests";
      if (!caller.writes.has(needed))
        throw new HttpError(403, "Resource not accessible by integration");
      const text = textOf(body.body);
      if (text.trim() === "") throw new HttpError(422, "Validation Failed");

      return commentJson(target.comment(number, text, caller.actor));
    },
  },
  {
    method: "GET",
    path: /^issues\/(\d+)\/(sub_issues|dependencies\/blocked_by)$/,
    handle: ({ repository: { issues, repo }, parts: [number, relation] }) => {
      const { subIssues, blockedBy } = issues.get(numberOf(number));

      return (relation === "sub_issues" ? subIssues : blockedBy).map((linked) =>
        issueJson(repo, issues.get(linked)),
      );
    },
  },
];
