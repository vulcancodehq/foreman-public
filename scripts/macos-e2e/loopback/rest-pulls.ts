import { isRecord } from "../../distribution/json.ts";
import type { CheckPatch } from "./checks.ts";
import type { CheckRun, Pull } from "./model.ts";
import { requireSquash, type PullPatch } from "./pulls.ts";
import type { FakeRepository } from "./repository.ts";
import { checkJson, commentJson, pullJson, reviewJson } from "./rest-json.ts";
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

const renderPull = async ({ repo, pulls }: FakeRepository, pull: Pull) =>
  pullJson(repo, pull, await pulls.mergeState(pull));

async function listPulls({ repository, query }: RestRequest) {
  const head = query.get("head")?.replace(/^[^:]*:/, "");
  const found = repository.pulls
    .all()
    .filter(inState(query))
    .filter(({ headRef }) => head === undefined || headRef === head)
    .sort(byUpdate);
  const rendered = [];
  for (const pull of found) rendered.push(await renderPull(repository, pull));

  return rendered;
}

const pullPatch = (body: Record<string, unknown>): PullPatch =>
  present({
    title: optional(body.title),
    body: optional(body.body),
    state: body.state === undefined ? undefined : openOrClosed(body.state),
    base: optional(body.base),
  });

const nullable = (value: unknown) =>
  value === undefined ? undefined : (optional(value) ?? null);

function checkPatch(body: Record<string, unknown>): CheckPatch {
  const output = isRecord(body.output) ? body.output : undefined;

  return present({
    name: optional(body.name),
    externalId: optional(body.external_id),
    status: optional(body.status),
    conclusion: optional(body.conclusion),
    output:
      output &&
      present({
        title: nullable(output.title),
        summary: nullable(output.summary),
        text: nullable(output.text),
      }),
  });
}

function listChecks({ repository, parts: [sha = ""], query }: RestRequest) {
  const { checks } = repository;
  const runs =
    query.get("filter") === "all" ? checks.all(sha) : checks.latest(sha);
  const name = query.get("check_name");

  return runs.filter((run: CheckRun) => name === null || run.name === name);
}

export const PULL_ROUTES: readonly Route[] = [
  { method: "GET", path: /^pulls$/, handle: listPulls },
  {
    method: "POST",
    path: /^pulls$/,
    permission: "pull_requests",
    status: 201,
    handle: async ({ repository, body, caller }) => {
      const draft = {
        title: textOf(body.title),
        body: textOf(body.body),
        head: textOf(body.head),
        base: textOf(body.base),
        draft: body.draft === true,
      };

      return renderPull(
        repository,
        await repository.pulls.create(draft, caller.actor),
      );
    },
  },
  {
    method: "GET",
    path: /^pulls\/(\d+)$/,
    handle: ({ repository, parts: [number] }) =>
      renderPull(repository, repository.pulls.get(numberOf(number))),
  },
  {
    method: "PATCH",
    path: /^pulls\/(\d+)$/,
    permission: "pull_requests",
    handle: async ({ repository, parts: [number], body, caller }) =>
      renderPull(
        repository,
        await repository.pulls.update(
          numberOf(number),
          pullPatch(body),
          caller.actor,
        ),
      ),
  },
  {
    method: "PUT",
    path: /^pulls\/(\d+)\/merge$/,
    permission: "contents",
    handle: async ({
      repository: { pulls },
      parts: [number],
      body,
      caller,
    }) => {
      requireSquash(body.merge_method, "squash");
      const pull = pulls.get(numberOf(number));
      const { mergeSha } = await pulls.merge(pull, body.sha, caller.actor);

      return { merged: true, sha: mergeSha };
    },
  },
  {
    method: "GET",
    path: /^pulls\/(\d+)\/files$/,
    handle: async ({ repository: { pulls, git }, parts: [number] }) => {
      const { baseRef, headSha } = pulls.get(numberOf(number));
      const compared = await git.compare(`refs/heads/${baseRef}`, headSha);

      return compared?.files ?? [];
    },
  },
  {
    method: "GET",
    path: /^pulls\/(\d+)\/reviews$/,
    handle: ({ repository: { pulls, repo }, parts: [number] }) => {
      const pull = pulls.get(numberOf(number));

      return pull.reviews.map((review) => reviewJson(repo, pull, review));
    },
  },
  {
    method: "POST",
    path: /^pulls\/(\d+)\/reviews$/,
    permission: "pull_requests",
    handle: async ({
      repository: { pulls, repo },
      parts: [part],
      body,
      caller,
    }) => {
      const pull = pulls.get(numberOf(part));
      const comments: unknown[] = Array.isArray(body.comments)
        ? body.comments
        : [];
      const review = await pulls.review(
        pull.number,
        {
          event: textOf(body.event),
          body: textOf(body.body),
          commitId: textOf(body.commit_id, pull.headSha),
          comments: comments.filter(isRecord).map((comment) => ({
            path: textOf(comment.path),
            line: Number(comment.line),
            body: textOf(comment.body),
          })),
        },
        caller.actor,
      );

      return reviewJson(repo, pull, review);
    },
  },
  {
    method: "PUT",
    path: /^pulls\/(\d+)\/reviews\/(\d+)(\/dismissals)?$/,
    permission: "pull_requests",
    handle: async ({
      repository: { pulls, repo },
      parts: [number, review, dismissal],
      body,
      caller,
    }) => {
      const pull = pulls.get(numberOf(number));
      const changed = await pulls.changeReview(
        [pull.number, numberOf(review)],
        dismissal ? { state: "DISMISSED" } : { body: textOf(body.body) },
        caller.actor,
      );

      return reviewJson(repo, pull, changed);
    },
  },
  {
    method: "GET",
    path: /^pulls\/(\d+)\/comments$/,
    handle: ({ repository: { pulls }, parts: [number], query }) =>
      pulls
        .get(numberOf(number))
        .reviewComments.filter(since(query, "createdAt"))
        .map(commentJson),
  },
  {
    method: "GET",
    path: /^pulls\/(\d+)\/reviews\/(\d+)\/comments$/,
    handle: ({ repository: { pulls }, parts: [number, review] }) =>
      pulls
        .get(numberOf(number))
        .reviewComments.filter(({ reviewId }) => reviewId === numberOf(review))
        .map(commentJson),
  },
  {
    method: "POST",
    path: /^pulls\/(\d+)\/comments\/(\d+)\/replies$/,
    permission: "pull_requests",
    status: 201,
    handle: ({
      repository: { pulls },
      parts: [number, parent],
      body,
      caller,
    }) =>
      commentJson(
        pulls.reply(
          [numberOf(number), numberOf(parent)],
          textOf(body.body),
          caller.actor,
        ),
      ),
  },
];

export const CHECK_ROUTES: readonly Route[] = [
  {
    method: "GET",
    path: /^commits\/([0-9a-f]{40})\/check-runs$/,
    handle: (request) => listChecks(request).map(checkJson),
  },
  {
    method: "GET",
    path: /^commits\/([0-9a-f]{40})\/status$/,
    handle: () => ({ state: "pending", statuses: [], total_count: 0 }),
  },
  {
    method: "POST",
    path: /^check-runs$/,
    permission: "checks",
    status: 201,
    handle: async ({ repository, body, caller }) =>
      checkJson(
        await repository.createCheck(
          textOf(body.head_sha),
          checkPatch(body),
          caller.actor,
        ),
      ),
  },
  {
    method: "PATCH",
    path: /^check-runs\/(\d+)$/,
    permission: "checks",
    handle: async ({ repository, parts: [id], body, caller }) =>
      checkJson(
        await repository.updateCheck(
          numberOf(id),
          checkPatch(body),
          caller.actor,
        ),
      ),
  },
];
