import { rows } from "../../packaging/json-fields.ts";
import type { TreeEntry } from "./bare-repository.ts";
import { DEFAULT_BRANCH, HttpError, notFound } from "./model.ts";
import type { FakeRepository } from "./repository.ts";
import { textOf, type RestRequest, type Route } from "./rest.ts";

const SHA_RE = /^[0-9a-f]{40}$/;

const compareStatus = (ahead: number, behind: number) => {
  if (ahead > 0) return behind > 0 ? "diverged" : "ahead";

  return behind > 0 ? "behind" : "identical";
};

/** Accepts a commit or the name of a branch. */
async function commitOf(
  { git }: FakeRepository,
  reference: string,
): Promise<string> {
  const commit = await git.resolve(
    SHA_RE.test(reference) ? reference : `refs/heads/${reference}`,
  );
  if (commit === null) throw notFound();

  return commit;
}

async function compare({
  repository,
  parts: [base = "", head = ""],
}: RestRequest) {
  const from = await commitOf(repository, base);
  const compared = await repository.git.compare(
    from,
    await commitOf(repository, head),
  );
  if (compared === null) throw notFound();
  const { ahead, behind, mergeBase, files } = compared;

  return {
    status: compareStatus(ahead, behind),
    ahead_by: ahead,
    behind_by: behind,
    total_commits: ahead,
    base_commit: { sha: from },
    merge_base_commit: { sha: mergeBase },
    files,
  };
}

const entryJson = (
  directory: string,
  { name, type, oid, size }: TreeEntry,
) => ({
  name,
  path: directory === "" ? name : `${directory}/${name}`,
  type: type === "tree" ? "dir" : "file",
  sha: oid,
  size: size ?? 0,
});

async function readContents({
  repository,
  parts: [path = ""],
  query,
  raw,
}: RestRequest) {
  const { git } = repository;
  const commit = await commitOf(repository, query.get("ref") ?? DEFAULT_BRANCH);
  const oid = await git.resolve(`${commit}:${path}`, "object");
  if (oid === null) throw notFound();
  if ((await git.objectType(oid)) === "tree")
    return (await git.tree(oid)).map((entry) => entryJson(path, entry));
  const contents = await git.blob(oid);
  if (raw) return contents;

  return {
    type: "file",
    name: path.split("/").at(-1),
    path,
    sha: oid,
    size: contents.length,
    encoding: "base64",
    content: contents.toString("base64"),
  };
}

async function writeContents({
  repository,
  parts: [path = ""],
  body,
  caller,
}: RestRequest) {
  const { git } = repository;
  const branch = textOf(body.branch, DEFAULT_BRANCH);
  const parent = await commitOf(repository, branch);
  const current = await git.resolve(`${parent}:${path}`, "object");
  if (current !== null && current !== body.sha)
    throw new HttpError(409, `${path} does not match ${textOf(body.sha)}`);
  const contents = Buffer.from(textOf(body.content), "base64");
  const files = [{ path, contents }];
  const sha = await repository.commit(
    branch,
    { parent, files, message: textOf(body.message) },
    caller.actor,
  );

  return { commit: { sha }, content: { path, size: contents.length } };
}

async function moveRef({
  repository,
  parts: [branch = ""],
  body,
  caller,
}: RestRequest) {
  if (body.force === true) throw new HttpError(422, "Force is not supported");
  const before = await commitOf(repository, branch);
  const after = await commitOf(repository, textOf(body.sha));
  await repository.moveBranch(branch, [before, after], caller.actor);

  return { ref: `refs/heads/${branch}`, object: { sha: after } };
}

export const GIT_ROUTES: readonly Route[] = [
  {
    method: "GET",
    path: /^$/,
    handle: ({ repository: { repo, isPrivate, nodeId } }) => ({
      node_id: nodeId,
      full_name: repo,
      name: repo.split("/")[1],
      private: isPrivate,
      default_branch: DEFAULT_BRANCH,
    }),
  },
  {
    method: "GET",
    path: /^commits$/,
    handle: async ({ repository, query }) => {
      const head = await commitOf(
        repository,
        query.get("sha") ?? DEFAULT_BRANCH,
      );
      const limit = Number(query.get("per_page") ?? 30);

      return (await repository.git.log(head, limit)).map((sha) => ({ sha }));
    },
  },
  {
    method: "GET",
    path: /^compare\/(.+?)\.\.\.(.+)$/,
    handle: compare,
  },
  { method: "GET", path: /^contents(?:\/(.+))?$/, handle: readContents },
  {
    method: "PUT",
    path: /^contents\/(.+)$/,
    permission: "contents",
    status: 201,
    handle: writeContents,
  },
  {
    method: "GET",
    path: /^git\/ref\/heads\/(.+)$/,
    handle: async ({ repository, parts: [branch = ""] }) => ({
      ref: `refs/heads/${branch}`,
      object: { type: "commit", sha: await commitOf(repository, branch) },
    }),
  },
  {
    method: "PATCH",
    path: /^git\/refs\/heads\/(.+)$/,
    permission: "contents",
    handle: moveRef,
  },
  {
    method: "GET",
    path: /^git\/blobs\/([0-9a-f]{40})$/,
    handle: async ({ repository: { git }, parts: [oid = ""], raw }) => {
      if ((await git.resolve(`${oid}^{blob}`, "object")) === null)
        throw notFound();
      const contents = await git.blob(oid);
      if (raw) return contents;

      return {
        sha: oid,
        size: contents.length,
        encoding: "base64",
        content: contents.toString("base64"),
      };
    },
  },
  {
    method: "POST",
    path: /^git\/blobs$/,
    permission: "contents",
    status: 201,
    handle: async ({ repository: { git }, body }) => ({
      sha: await git.writeBlob(
        Buffer.from(
          textOf(body.content),
          body.encoding === "base64" ? "base64" : "utf8",
        ),
      ),
    }),
  },
  {
    method: "GET",
    path: /^git\/commits\/([0-9a-f]{40})$/,
    handle: async ({ repository, parts: [sha = ""] }) => {
      const commit = await commitOf(repository, sha);

      return {
        sha: commit,
        tree: { sha: await repository.git.treeOf(commit) },
      };
    },
  },
  {
    method: "POST",
    path: /^git\/trees$/,
    permission: "contents",
    status: 201,
    handle: async ({ repository: { git }, body }) => ({
      sha: await git.writeTree(
        textOf(body.base_tree),
        rows(body, "tree").map(({ path, sha }) => ({
          path: textOf(path),
          oid: sha === null ? null : textOf(sha),
        })),
      ),
    }),
  },
  {
    method: "POST",
    path: /^git\/commits$/,
    permission: "contents",
    status: 201,
    handle: async ({ repository: { git }, body }) => ({
      sha: await git.commitTree(
        textOf(body.tree),
        Array.isArray(body.parents) ? body.parents.map(String) : [],
        textOf(body.message),
      ),
    }),
  },
];
