import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { jsonRecord } from "../../scripts/distribution/json.ts";

const STATE_REF = "refs/foreman/release-state";

type Body = Record<string, unknown>;

interface Commit {
  tree: string;
  parents: unknown;
  message: string;
}

export const httpError = (message: string, status: number) =>
  new Error(`gh api failed (1): gh: ${message} (HTTP ${status})`);

export function textField(body: Body, key: string): string {
  const value = body[key];
  assert.ok(typeof value === "string", `Expected string ${key}`);

  return value;
}

class Objects<T> extends Map<string, T> {
  read(id: string): T {
    const object = this.get(id);
    if (object === undefined) throw httpError("Not Found", 404);

    return object;
  }

  write(value: T, identity: unknown = value): { sha: string } {
    const sha = createHash("sha1")
      .update(JSON.stringify(identity))
      .digest("hex");
    this.set(sha, value);

    return { sha };
  }
}

function applyTree(files: Map<string, string>, body: Body) {
  assert.ok(Array.isArray(body.tree));
  for (const item of body.tree.map(jsonRecord)) {
    const path = textField(item, "path");
    if (item.sha !== null) files.set(path, textField(item, "sha"));
    else if (!files.delete(path)) throw httpError("BadObjectState", 422);
  }

  return files;
}

class StateRef {
  readonly blobs = new Objects<string>();
  readonly trees = new Objects<Map<string, string>>();
  readonly commits = new Objects<Commit>();
  readonly log: string[];
  head: string | null = null;

  constructor(log: string[]) {
    this.log = log;
  }

  move(sha: string) {
    this.head = sha;
    this.log.push(`state ${this.commits.read(sha).message}`);

    return { object: { sha } };
  }

  files(): Record<string, unknown> {
    const tree = this.head
      ? this.trees.read(this.commits.read(this.head).tree)
      : [];

    return Object.fromEntries(
      Array.from(tree, ([path, sha]): [string, unknown] => [
        path,
        JSON.parse(this.blobs.read(sha)),
      ]),
    );
  }
}

const refWrites = (ref: StateRef): Record<string, (body: Body) => object> => ({
  "POST git/blobs": (body) => ref.blobs.write(textField(body, "content")),
  "POST git/trees"(body) {
    const base = body.base_tree;
    const files = applyTree(
      new Map(typeof base === "string" ? ref.trees.read(base) : []),
      body,
    );

    return ref.trees.write(files, [...files]);
  },
  "POST git/commits"(body) {
    const commit = {
      tree: textField(body, "tree"),
      parents: body.parents,
      message: textField(body, "message"),
    };

    return ref.commits.write(commit, [commit, ref.commits.size]);
  },
  "POST git/refs"(body) {
    assert.equal(body.ref, STATE_REF);
    if (ref.head) throw httpError("Reference already exists", 422);

    return ref.move(textField(body, "sha"));
  },
  [`PATCH git/${STATE_REF}`](body) {
    assert.equal(body.force, false);
    const sha = textField(body, "sha");
    const [parent] = [ref.commits.read(sha).parents].flat();
    if (parent !== ref.head)
      throw httpError("Update is not a fast forward", 422);

    return ref.move(sha);
  },
});

const objectReads = (
  ref: StateRef,
): Record<string, (sha: string) => object> => ({
  commits: (sha) => ({ sha, tree: { sha: ref.commits.read(sha).tree } }),
  trees: (sha) => ({
    truncated: false,
    tree: [...ref.trees.read(sha)].flatMap(([path, blob]) => [
      { path: path.split("/")[0], type: "tree", sha },
      { path, type: "blob", sha: blob },
    ]),
  }),
  blobs: (sha) => ({
    encoding: "base64",
    content: Buffer.from(ref.blobs.read(sha)).toString("base64"),
  }),
});

/** An in-memory `refs/foreman/release-state` that logs every ref update. */
export function releaseStateRef(log: string[]) {
  const ref = new StateRef(log);
  const writes = refWrites(ref);
  const reads = objectReads(ref);

  return {
    commits: ref.commits,
    files: () => ref.files(),
    write(endpoint: string, body: Body) {
      const handler = writes[endpoint];
      assert.ok(handler, `Unexpected write ${endpoint}`);

      return handler(body);
    },
    read(path: string): object | undefined {
      if (ref.head && path === "git/ref/foreman/release-state")
        return { object: { type: "commit", sha: ref.head } };
      const [, kind = "", id = ""] =
        /^git\/(commits|trees|blobs)\/([0-9a-f]{40})/.exec(path) ?? [];

      return reads[kind]?.(id);
    },
  };
}
