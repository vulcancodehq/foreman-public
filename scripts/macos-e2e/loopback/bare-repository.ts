import { execFile } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const IDENTITY = {
  GIT_AUTHOR_NAME: "Foreman E2E Fixture",
  GIT_AUTHOR_EMAIL: "fixture@example.test",
  GIT_COMMITTER_NAME: "Foreman E2E Fixture",
  GIT_COMMITTER_EMAIL: "fixture@example.test",
};
const MAX_OUTPUT_BYTES = 64 * 1024 * 1024;
const TIMEOUT_MS = 30_000;

export class GitFailure extends Error {}

interface GitOutput {
  code: number;
  stdout: Buffer;
}

interface GitInput {
  input?: Buffer | string;
  index?: string;
  protocol?: string;
}

export interface TreeEntry {
  name: string;
  mode: string;
  type: "blob" | "tree" | "commit";
  oid: string;
  size: number | null;
}

export interface FileChange {
  path: string;
  /** Null deletes the file. */
  contents: Buffer | null;
}

export interface ChangedFile {
  filename: string;
  status: "added" | "removed" | "modified" | "renamed";
  previous_filename?: string;
  patch: string;
}

export interface Comparison {
  mergeBase: string;
  ahead: number;
  behind: number;
  files: ChangedFile[];
}

const STATUS = new Map<string, ChangedFile["status"]>([
  ["A", "added"],
  ["D", "removed"],
  ["R", "renamed"],
]);

/** A bare repository that only this process writes. Every read asks Git, so nothing is cached. */
export class BareRepository {
  readonly path: string;

  constructor(path: string) {
    this.path = path;
  }

  #run(
    args: readonly string[],
    { input, index, protocol }: GitInput = {},
  ): Promise<GitOutput> {
    const { PATH = "", HOME = "/" } = process.env;

    return new Promise((resolve, reject) => {
      const child = execFile(
        "git",
        ["--git-dir", this.path, ...args],
        {
          encoding: "buffer",
          maxBuffer: MAX_OUTPUT_BYTES,
          timeout: TIMEOUT_MS,
          env: {
            PATH,
            HOME,
            ...IDENTITY,
            LC_ALL: "C",
            GIT_CONFIG_NOSYSTEM: "1",
            GIT_CONFIG_GLOBAL: "/dev/null",
            ...(index === undefined ? {} : { GIT_INDEX_FILE: index }),
            ...(protocol ? { GIT_PROTOCOL: protocol } : {}),
          },
        },
        (error, stdout) => {
          if (error && typeof error.code !== "number")
            reject(new GitFailure(`git ${String(args[0])} did not finish`));
          else resolve({ code: Number(error?.code ?? 0), stdout });
        },
      );
      child.stdin?.on("error", () => child.stdin?.destroy());
      child.stdin?.end(input);
    });
  }

  async #output(args: readonly string[], options?: GitInput): Promise<Buffer> {
    const { code, stdout } = await this.#run(args, options);
    if (code !== 0)
      throw new GitFailure(`git ${String(args[0])} ended with ${String(code)}`);

    return stdout;
  }

  async #text(args: readonly string[], options?: GitInput): Promise<string> {
    return (await this.#output(args, options)).toString("utf8").trim();
  }

  /** Resolves a revision, or returns null when the repository does not have it. */
  async resolve(
    revision: string,
    type: "commit" | "object" = "commit",
  ): Promise<string | null> {
    const spec = type === "commit" ? `${revision}^{commit}` : revision;
    const args = ["rev-parse", "--verify", "--quiet", "--end-of-options", spec];
    const { code, stdout } = await this.#run(args);

    return code === 0 ? stdout.toString("utf8").trim() : null;
  }

  /** Answers one stateless request of a Git client, or lists the refs when there is none. */
  uploadPack(protocol: string, request?: Buffer): Promise<Buffer> {
    const mode = request ? [] : ["--advertise-refs"];

    return this.#output(
      ["upload-pack", "--strict", "--stateless-rpc", ...mode, this.path],
      { input: request, protocol },
    );
  }

  async objectType(oid: string): Promise<string> {
    return this.#text(["cat-file", "-t", oid]);
  }

  blob(oid: string): Promise<Buffer> {
    return this.#output(["cat-file", "blob", oid]);
  }

  writeBlob(contents: Buffer): Promise<string> {
    return this.#text(["hash-object", "-w", "--stdin"], { input: contents });
  }

  async tree(oid: string): Promise<TreeEntry[]> {
    const listing = await this.#output(["ls-tree", "-l", "-z", oid]);

    return listing
      .toString("utf8")
      .split("\0")
      .filter(Boolean)
      .map((line) => {
        const [, mode = "", type, object = "", size, name = ""] =
          /^(\d+) (\w+) ([0-9a-f]+)\s+(-|\d+)\t([^]+)$/.exec(line) ?? [];
        if (type !== "blob" && type !== "tree" && type !== "commit")
          throw new GitFailure("git ls-tree printed an unknown entry");

        return {
          name,
          mode,
          type,
          oid: object,
          size: size === "-" ? null : Number(size),
        };
      });
  }

  async treeOf(commit: string): Promise<string> {
    return this.#text(["rev-parse", "--verify", `${commit}^{tree}`]);
  }

  async parents(commit: string): Promise<string[]> {
    const line = await this.#text(["rev-list", "--parents", "-n1", commit]);

    return line.split(" ").slice(1);
  }

  /** The author date of a commit in ISO 8601. */
  async committedAt(commit: string): Promise<string> {
    const seconds = await this.#text(["log", "-1", "--format=%ct", commit]);

    return new Date(Number(seconds) * 1000).toISOString();
  }

  async log(revision: string, limit: number): Promise<string[]> {
    const args = ["rev-list", `--max-count=${String(limit)}`, revision, "--"];

    return (await this.#text(args)).split("\n").filter(Boolean);
  }

  /** The last commit that touched `path`. */
  async lastChange(revision: string, path: string): Promise<string | null> {
    const args = ["log", "-1", "--format=%H", revision, "--", path];

    return (await this.#text(args)) || null;
  }

  /** Writes a tree that applies `changes` to `base`. */
  async writeTree(
    base: string,
    changes: readonly { path: string; oid: string | null }[],
  ): Promise<string> {
    const directory = mkdtempSync(join(tmpdir(), "foreman-e2e-index-"));
    const index = join(directory, "index");
    const zero = "0".repeat(40);
    const input = changes
      .map(({ path, oid }) =>
        oid === null ? `0 ${zero}\t${path}\0` : `100644 ${oid}\t${path}\0`,
      )
      .join("");
    try {
      await this.#output(["read-tree", base], { index });
      const update = ["update-index", "-z", "--add", "--index-info"];
      await this.#output(update, { index, input });

      return await this.#text(["write-tree"], { index });
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  }

  commitTree(
    tree: string,
    parents: readonly string[],
    message: string,
  ): Promise<string> {
    const flags = parents.flatMap((parent) => ["-p", parent]);

    return this.#text(["commit-tree", tree, ...flags], { input: message });
  }

  /** Commits `changes` on top of `parent` without moving a ref. */
  async commitFiles(
    parent: string,
    changes: readonly FileChange[],
    message: string,
  ): Promise<string> {
    const staged = [];
    for (const { path, contents } of changes)
      staged.push({
        path,
        oid: contents === null ? null : await this.writeBlob(contents),
      });
    const tree = await this.writeTree(parent, staged);

    return this.commitTree(tree, [parent], message);
  }

  /** Moves `ref` only from `expected`. Null creates the ref. */
  async updateRef(
    ref: string,
    oid: string,
    expected: string | null,
  ): Promise<boolean> {
    const from = expected ?? "0".repeat(40);
    const { code } = await this.#run(["update-ref", ref, oid, from]);

    return code === 0;
  }

  async isAncestor(ancestor: string, commit: string): Promise<boolean> {
    const args = ["merge-base", "--is-ancestor", ancestor, commit];

    return (await this.#run(args)).code === 0;
  }

  /** The merged tree, or null when Git finds a conflict. */
  async mergeTree(base: string, head: string): Promise<string | null> {
    const { code, stdout } = await this.#run([
      "merge-tree",
      "--write-tree",
      base,
      head,
    ]);
    if (code > 1) throw new GitFailure("git merge-tree failed");

    return code === 0 ? stdout.toString("utf8").trim() : null;
  }

  async compare(base: string, head: string): Promise<Comparison | null> {
    const { code, stdout } = await this.#run(["merge-base", base, head]);
    if (code !== 0) return null;
    const mergeBase = stdout.toString("utf8").trim();
    const range = `${base}...${head}`;
    const counts = await this.#text([
      "rev-list",
      "--left-right",
      "--count",
      range,
    ]);
    const [behind = 0, ahead = 0] = counts.split(/\s+/).map(Number);

    return {
      mergeBase,
      ahead,
      behind,
      files: await this.#changedFiles(mergeBase, head),
    };
  }

  async #changedFiles(from: string, to: string): Promise<ChangedFile[]> {
    const listing = await this.#output([
      "diff-tree",
      "-r",
      "-M",
      "--name-status",
      "-z",
      from,
      to,
    ]);
    const fields = listing.toString("utf8").split("\0").filter(Boolean);
    const files: ChangedFile[] = [];
    while (fields.length > 0) {
      const status = STATUS.get(fields.shift()?.charAt(0) ?? "") ?? "modified";
      const previous = status === "renamed" ? fields.shift() : undefined;
      const filename = fields.shift() ?? "";
      const paths = previous === undefined ? [filename] : [previous, filename];
      const diff = await this.#text([
        "diff-tree",
        "-p",
        "-M",
        from,
        to,
        "--",
        ...paths,
      ]);
      files.push({
        filename,
        status,
        ...(previous === undefined ? {} : { previous_filename: previous }),
        patch: diff.slice(Math.max(0, diff.indexOf("@@"))),
      });
    }

    return files;
  }
}
