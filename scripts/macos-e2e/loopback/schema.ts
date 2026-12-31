import { isRecord } from "../../distribution/json.ts";
import {
  GraphqlObject,
  GraphqlError,
  connection,
  type Arguments,
} from "./graphql.ts";
import type { Actor } from "./identities.ts";
import {
  DEFAULT_BRANCH,
  closingReferences,
  type Issue,
  type Milestone,
  type Pull,
} from "./model.ts";
import type { FakeRepository } from "./repository.ts";

const SHA_RE = /^[0-9a-f]{40}$/;
const EXPRESSION_RE = /^([^:]+)(?::(.*))?$/;

const missing = (type: string, what: unknown) =>
  new GraphqlError(
    "NOT_FOUND",
    `Could not resolve to a ${type} with the ${typeof what === "number" ? "number" : "name"} of ${String(what)}.`,
  );

const actorObject = ({ login, type }: Actor) =>
  new GraphqlObject(type, { login: login.replace(/\[bot\]$/, "") });

const namedObjects = (type: string, names: readonly string[]) =>
  names.map((name) => new GraphqlObject(type, { name }));

const milestoneObject = ({ number, title, state }: Milestone) =>
  new GraphqlObject("Milestone", {
    number,
    title,
    state: state.toUpperCase(),
  });

const inStates = (states: unknown, state: string) =>
  states === undefined || [states].flat().includes(state.toUpperCase());

export class Schema {
  readonly #repository: FakeRepository;

  constructor(repository: FakeRepository) {
    this.#repository = repository;
  }

  query(): GraphqlObject {
    return new GraphqlObject("Query", {
      repository: ({ owner, name }: Arguments) => {
        const slug = `${String(owner)}/${String(name)}`;
        if (slug.toLowerCase() !== this.#repository.repo)
          throw missing("Repository", slug);

        return this.repositoryObject();
      },
      search: (args: Arguments) => this.#search(args),
    });
  }

  repositoryObject(): GraphqlObject {
    const { repo, nodeId, isPrivate, issues, pulls } = this.#repository;

    return new GraphqlObject("Repository", {
      id: nodeId,
      nameWithOwner: repo,
      isPrivate,
      defaultBranchRef: () => this.#defaultBranch(),
      ...this.#catalogFields(),
      object: (args: Arguments) => this.#gitObject(args),
      issue: ({ number }: Arguments) => {
        const issue = issues.find(Number(number));
        if (!issue) throw missing("Issue", number);

        return this.issueObject(issue);
      },
      pullRequest: ({ number }: Arguments) => {
        const pull = pulls.find(Number(number));
        if (!pull) throw missing("PullRequest", number);

        return this.pullObject(pull);
      },
      pullRequests: (args: Arguments) =>
        connection(
          pulls
            .all()
            .filter(({ state, mergedAt }) =>
              inStates(args.states, mergedAt === null ? state : "merged"),
            )
            .map((pull) => this.pullObject(pull)),
          args,
        ),
      milestones: (args: Arguments) =>
        connection(
          issues
            .milestones()
            .filter(({ state }) => inStates(args.states, state))
            .filter(({ title }) =>
              title.includes(typeof args.query === "string" ? args.query : ""),
            )
            .map(milestoneObject),
          args,
        ),
      issues: (args: Arguments) => this.#issues(args),
      projectsV2: (args: Arguments) => connection([], args),
    });
  }

  async #defaultBranch(): Promise<GraphqlObject> {
    const oid = await this.#repository.branch(DEFAULT_BRANCH);

    return new GraphqlObject("Ref", {
      name: DEFAULT_BRANCH,
      target: oid && this.commitObject(oid),
    });
  }

  #catalogFields(): Record<string, unknown> {
    const { issues, pinnedIssues } = this.#repository;

    return {
      autoMergeAllowed: true,
      squashMergeAllowed: true,
      mergeCommitAllowed: false,
      rebaseMergeAllowed: false,
      pinnedIssues: (args: Arguments) =>
        connection(
          pinnedIssues.flatMap((number) => {
            const issue = issues.find(number);

            return issue
              ? [
                  new GraphqlObject("PinnedIssue", {
                    issue: this.issueObject(issue),
                  }),
                ]
              : [];
          }),
          args,
        ),
      issueTypes: (args: Arguments) =>
        connection(
          namedObjects("IssueType", ["Task", "Bug", "Feature", "Epic"]),
          args,
        ),
      labels: (args: Arguments) =>
        connection(namedObjects("Label", this.#repository.labels()), args),
    };
  }

  commitObject(oid: string): GraphqlObject {
    const { git, pulls, repo } = this.#repository;

    return new GraphqlObject("Commit", {
      oid,
      url: `https://github.com/${repo}/commit/${oid}`,
      committedDate: () => git.committedAt(oid),
      parents: async (args: Arguments) =>
        connection(
          (await git.parents(oid)).map((parent) => this.commitObject(parent)),
          args,
        ),
      file: async ({ path }: Arguments) => {
        const file = await git.resolve(`${oid}:${String(path)}`, "object");

        return file && new GraphqlObject("TreeEntry", { oid: file });
      },
      history: async ({ path, ...args }: Arguments) => {
        const last = await git.lastChange(oid, String(path));

        return connection(last ? [this.commitObject(last)] : [], args);
      },
      associatedPullRequests: (args: Arguments) =>
        connection(
          pulls
            .all()
            .filter(({ mergeSha, headSha }) =>
              [mergeSha, headSha].includes(oid),
            )
            .map((pull) => this.pullObject(pull)),
          args,
        ),
    });
  }

  async #gitObject({
    expression,
    oid,
  }: Arguments): Promise<GraphqlObject | null> {
    const { git } = this.#repository;
    const [, revision = "", path] =
      EXPRESSION_RE.exec(String(expression ?? oid)) ?? [];
    const commit = await git.resolve(
      SHA_RE.test(revision) ? revision : `refs/heads/${revision}`,
    );
    if (commit === null) return null;
    if (path === undefined) return this.commitObject(commit);
    const found = await git.resolve(`${commit}:${path}`, "object");
    if (found === null) return null;

    return (await git.objectType(found)) === "tree"
      ? this.#tree(found)
      : this.#blob(found);
  }

  #tree(oid: string): GraphqlObject {
    return new GraphqlObject("Tree", {
      oid,
      entries: async () =>
        (await this.#repository.git.tree(oid)).map(
          ({ name, mode, type, oid: entry, size }) =>
            new GraphqlObject("TreeEntry", {
              name,
              type,
              oid: entry,
              size: size ?? 0,
              mode: Number.parseInt(mode, 8),
            }),
        ),
    });
  }

  async #blob(oid: string): Promise<GraphqlObject> {
    const contents = await this.#repository.git.blob(oid);
    const isBinary = contents.includes(0);

    return new GraphqlObject("Blob", {
      oid,
      isBinary,
      byteSize: contents.length,
      isTruncated: false,
      text: isBinary ? null : contents.toString("utf8"),
    });
  }

  #related(numbers: readonly number[]) {
    return (args: Arguments) =>
      connection(
        numbers.flatMap((number) => {
          const issue = this.#repository.issues.find(number);

          return issue ? [this.issueObject(issue)] : [];
        }),
        args,
      );
  }

  issueObject(issue: Issue): GraphqlObject {
    const { issues } = this.#repository;

    const linked = (number: number | null) => () => {
      const found = number === null ? undefined : issues.find(number);

      return found && this.issueObject(found);
    };

    return new GraphqlObject("Issue", {
      id: issue.nodeId,
      number: issue.number,
      title: issue.title,
      body: issue.body,
      state: issue.state.toUpperCase(),
      stateReason: issue.stateReason?.toUpperCase(),
      updatedAt: issue.updatedAt,
      repository: () => this.repositoryObject(),
      author: actorObject(issue.author),
      issueType:
        issue.type && new GraphqlObject("IssueType", { name: issue.type }),
      milestone: issue.milestone && milestoneObject(issue.milestone),
      labels: (args: Arguments) =>
        connection(namedObjects("Label", issue.labels), args),
      blockedBy: this.#related(issue.blockedBy),
      subIssues: this.#related(issue.subIssues),
      parent: linked(issue.parent),
      duplicateOf: linked(issue.duplicateOf),
      userContentEdits: (args: Arguments) => connection([], args),
    });
  }

  pullObject(pull: Pull): GraphqlObject {
    const { pulls, issues } = this.#repository;
    const closing = closingReferences(pull.body).filter(
      (number) => issues.find(number) !== undefined,
    );

    return new GraphqlObject("PullRequest", {
      id: pull.nodeId,
      number: pull.number,
      title: pull.title,
      body: pull.body,
      state: pull.mergedAt === null ? pull.state.toUpperCase() : "MERGED",
      merged: pull.mergedAt !== null,
      mergedAt: pull.mergedAt,
      isDraft: pull.draft,
      updatedAt: pull.updatedAt,
      headRefName: pull.headRef,
      headRefOid: pull.headSha,
      baseRefName: pull.baseRef,
      baseRefOid: pull.baseSha,
      changedFiles: async () =>
        (await this.#repository.changedFiles(pull)).length,
      headRepository: () => this.repositoryObject(),
      baseRepository: () => this.repositoryObject(),
      author: actorObject(pull.author),
      mergeable: async () => (await pulls.mergeState(pull)).mergeable,
      mergeStateStatus: async () => (await pulls.mergeState(pull)).status,
      mergeCommit: pull.mergeSha && this.commitObject(pull.mergeSha),
      autoMergeRequest:
        pull.autoMerge &&
        new GraphqlObject("AutoMergeRequest", {
          mergeMethod: "SQUASH",
          enabledAt: pull.autoMerge.enabledAt,
          enabledBy: actorObject(pull.autoMerge.enabledBy),
        }),
      closingIssuesReferences: this.#related(closing),
      timelineItems: (args: Arguments) => this.#timeline(pull, args),
      commits: (args: Arguments) =>
        connection(
          [
            new GraphqlObject("PullRequestCommit", {
              commit: this.commitObject(pull.headSha),
            }),
          ],
          args,
        ),
    });
  }

  /** The API has no force push, so only the arming events can be asked for. */
  #timeline(pull: Pull, { itemTypes, ...args }: Arguments): GraphqlObject {
    const wanted = [itemTypes].flat().includes("AUTO_MERGE_ENABLED_EVENT");

    return connection(
      (wanted ? pull.armingEvents : []).map(
        ({ kind, actor, createdAt }) =>
          new GraphqlObject(kind, { createdAt, actor: actorObject(actor) }),
      ),
      args,
    );
  }

  #issues({ states, filterBy, orderBy, ...args }: Arguments): GraphqlObject {
    const filter: Arguments = isRecord(filterBy) ? filterBy : {};
    const labels = [filter.labels ?? []].flat();
    const found = this.#repository.issues
      .all()
      .filter(({ state }) => inStates(states, state))
      .filter((issue) =>
        labels.every((label) => issue.labels.some((name) => name === label)),
      )
      .filter(
        ({ milestone }) =>
          filter.milestoneNumber === undefined ||
          String(milestone?.number) === filter.milestoneNumber,
      );
    if (orderBy !== undefined)
      found.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt));

    return connection(
      found.map((issue) => this.issueObject(issue)),
      args,
    );
  }

  #search({ query, ...args }: Arguments): GraphqlObject {
    const [, repo, type] =
      /^repo:(\S+) is:issue is:closed type:"([^"]+)"$/.exec(String(query)) ??
      [];
    if (repo !== this.#repository.repo)
      throw new GraphqlError("UNPROCESSABLE", "The search is not supported");
    const found = this.#repository.issues
      .all()
      .filter((issue) => issue.state === "closed" && issue.type === type)
      .map((issue) => this.issueObject(issue));
    const page = connection(found, args);

    return new GraphqlObject("SearchResultItemConnection", {
      ...page.fields,
      issueCount: found.length,
    });
  }
}
