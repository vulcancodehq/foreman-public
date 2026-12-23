import { GraphqlError, GraphqlObject, type Arguments } from "./graphql.ts";
import type { Caller, Permission } from "./identities.ts";
import { HttpError, type Issue, type Pull } from "./model.ts";
import { Unprocessable, requireSquash } from "./pulls.ts";
import type { FakeRepository } from "./repository.ts";
import type { Schema } from "./schema.ts";
import { isRecord } from "../../distribution/json.ts";
import { rows } from "../../packaging/json-fields.ts";

/** GitHub lets an App merge only when it may also write contents. */
const MERGES = ["contents", "pull_requests"] as const;

const fields = (value: unknown) => (isRecord(value) ? value : {});

const branchName = (raw: unknown) => String(raw).replace(/^refs\/heads\//, "");

/** Answers a refusal of the state model with the error type that GitHub uses for it. */
async function refusable<T>(work: () => Promise<T> | T): Promise<T> {
  try {
    return await work();
  } catch (error) {
    if (error instanceof Unprocessable || error instanceof HttpError)
      throw new GraphqlError("UNPROCESSABLE", error.message);
    throw error;
  }
}

export class Mutations {
  readonly #repository: FakeRepository;
  readonly #schema: Schema;
  readonly #caller: Caller;

  constructor(repository: FakeRepository, schema: Schema, caller: Caller) {
    this.#repository = repository;
    this.#schema = schema;
    this.#caller = caller;
  }

  #allowed(
    permissions: readonly Permission[],
    resolve: (input: Record<string, unknown>) => Promise<GraphqlObject>,
  ) {
    return ({ input }: Arguments) => {
      if (!permissions.every((name) => this.#caller.writes.has(name)))
        throw new GraphqlError(
          "FORBIDDEN",
          "Resource not accessible by integration",
        );

      return refusable(() => resolve(fields(input)));
    };
  }

  root(): GraphqlObject {
    const { actor } = this.#caller;
    const { pulls } = this.#repository;

    const onPull = (
      permissions: readonly Permission[],
      change: (pull: Pull, input: Record<string, unknown>) => Promise<Pull>,
    ) =>
      this.#allowed(permissions, async (input) => {
        const pull = pulls.byNodeId(input.pullRequestId);
        if (!pull) throw new GraphqlError("NOT_FOUND", "Unknown pull request");
        await change(pull, input);

        return new GraphqlObject("Payload", {
          pullRequest: this.#schema.pullObject(pull),
        });
      });

    return new GraphqlObject("Mutation", {
      enablePullRequestAutoMerge: onPull(MERGES, (pull, input) => {
        requireSquash(input.mergeMethod, "SQUASH");

        return pulls.enableAutoMerge(pull, input.expectedHeadOid, actor);
      }),
      disablePullRequestAutoMerge: onPull(MERGES, (pull) =>
        pulls.disableAutoMerge(pull, actor),
      ),
      mergePullRequest: onPull(MERGES, (pull, input) => {
        requireSquash(input.mergeMethod, "SQUASH");

        return pulls.merge(pull, input.expectedHeadOid, actor);
      }),
      markPullRequestReadyForReview: onPull(["pull_requests"], (pull) =>
        pulls.update(pull.number, { draft: false }, actor),
      ),
      ...this.#relations(),
      createRef: this.#allowed(["contents"], (input) => this.#createRef(input)),
      createCommitOnBranch: this.#allowed(["contents"], (input) =>
        this.#createCommit(input),
      ),
    });
  }

  #relations(): Record<string, unknown> {
    const { actor } = this.#caller;
    const { issues } = this.#repository;

    const onIssues = (
      key: "blockingIssueId" | "subIssueId" | "duplicateIssueId",
      change: (issue: Issue, other: Issue) => void,
    ) =>
      this.#allowed(["issues"], (input) => {
        const issue = issues.byNodeId(input.issueId);
        const other = issues.byNodeId(input[key]);
        if (!issue || !other)
          throw new GraphqlError("NOT_FOUND", "Unknown issue");
        change(issue, other);

        return Promise.resolve(
          new GraphqlObject("Payload", {
            issue: this.#schema.issueObject(issue),
          }),
        );
      });

    return {
      addBlockedBy: onIssues("blockingIssueId", (issue, blocker) => {
        issues.relate("blockedBy", issue, blocker);
      }),
      removeBlockedBy: onIssues("blockingIssueId", (issue, blocker) => {
        issues.unblock(issue, blocker);
      }),
      addSubIssue: onIssues("subIssueId", (issue, child) => {
        issues.relate("subIssues", issue, child);
      }),
      closeIssue: onIssues("duplicateIssueId", (issue, original) => {
        issue.duplicateOf = original.number;
        issues.update(
          issue.number,
          { state: "closed", stateReason: "duplicate" },
          actor,
        );
      }),
    };
  }

  async #createRef(input: Record<string, unknown>): Promise<GraphqlObject> {
    const repository = this.#repository;
    if (input.repositoryId !== repository.nodeId)
      throw new GraphqlError("NOT_FOUND", "Unknown repository");
    const ref = String(input.name);
    if ((await repository.branch(branchName(ref))) !== null)
      throw new Unprocessable(
        `A ref named "${ref}" already exists in the repository.`,
      );
    await repository.createBranch(
      branchName(ref),
      String(input.oid),
      this.#caller.actor,
    );

    return new GraphqlObject("Payload", {
      ref: new GraphqlObject("Ref", { name: branchName(ref) }),
    });
  }

  async #createCommit(input: Record<string, unknown>): Promise<GraphqlObject> {
    const repository = this.#repository;
    const target = fields(input.branch);
    const slug = String(target.repositoryNameWithOwner).toLowerCase();
    const branch = branchName(target.branchName);
    if (slug !== repository.repo)
      throw new GraphqlError("NOT_FOUND", "Unknown repository");
    const parent = await repository.branch(branch);
    if (parent === null)
      throw new GraphqlError("NOT_FOUND", `No ref found for "${branch}"`);
    if (parent !== input.expectedHeadOid)
      throw new GraphqlError(
        "STALE_DATA",
        `Expected branch to point to "${String(input.expectedHeadOid)}" but it did not. Pull and try again.`,
      );
    const { headline, body } = fields(input.message);
    const oid = await repository.commit(
      branch,
      {
        parent,
        files: fileChanges(fields(input.fileChanges)),
        message: [headline, body].filter(Boolean).join("\n\n"),
      },
      this.#caller.actor,
    );

    return new GraphqlObject("Payload", {
      commit: this.#schema.commitObject(oid),
    });
  }
}

function fileChanges(changes: Record<string, unknown>) {
  const listed = (key: string) =>
    changes[key] === undefined ? [] : rows(changes, key);

  return [
    ...listed("additions").map(({ path, contents }) => ({
      path: String(path),
      contents: Buffer.from(String(contents), "base64"),
    })),
    ...listed("deletions").map(({ path }) => ({
      path: String(path),
      contents: null,
    })),
  ];
}
