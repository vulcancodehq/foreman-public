import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, writeFileSync } from "node:fs";
import { createServer, type Server } from "node:http";
import { dirname, join } from "node:path";
import type { TestContext } from "node:test";
import { isRecord, jsonRecord } from "../../scripts/distribution/json.ts";
import { FIXTURE_REPO } from "../../scripts/macos-e2e/lib/fixture.ts";
import {
  FakeGithub,
  type FakeGithubOptions,
} from "../../scripts/macos-e2e/loopback/fake-github.ts";
import {
  CI_ACTOR,
  MAINTAINER,
  syntheticToken,
} from "../../scripts/macos-e2e/loopback/identities.ts";
import { temporaryDirectory } from "./macos-e2e.ts";

const SECRET = "synthetic-webhook-secret";
export const CI = "CI";
export const REVIEW = "Pair review";

export interface Received {
  event: string;
  id: string;
  signed: boolean;
  payload: Record<string, unknown>;
}

export interface Reply {
  status: number;
  headers: Headers;
  bytes: Buffer;
  body: Record<string, unknown>;
  list: Record<string, unknown>[];
}

/** Creates a bare repository whose main branch holds `files`. */
export function bareRepository(
  root: string,
  name: string,
  files: Readonly<Record<string, string>>,
): string {
  const work = join(root, `${name}-work`);
  for (const [path, contents] of Object.entries(files)) {
    mkdirSync(dirname(join(work, path)), { recursive: true });
    writeFileSync(join(work, path), contents);
  }

  const git = (...args: string[]) =>
    execFileSync("git", args, { cwd: work, stdio: "ignore" });

  git("init", "--initial-branch=main");
  git("add", "--all");
  git("commit", "--message=Synthetic");
  const bare = join(root, `${name}.git`);
  git("clone", "--bare", work, bare);

  return bare;
}

async function listen(t: TestContext, server: Server): Promise<string> {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  t.after(() => {
    server.close();
    server.closeAllConnections();
  });

  const address = server.address();
  if (address === null || typeof address === "string")
    throw new Error("The server has no port");

  return `http://127.0.0.1:${String(address.port)}`;
}

/** Collects webhook deliveries and verifies each signature as Foreman does. */
export async function webhookReceiver(t: TestContext) {
  const received: Received[] = [];
  const server = createServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on("data", (chunk: Buffer) => chunks.push(chunk));
    request.on("end", () => {
      const raw = Buffer.concat(chunks);
      const digest = createHmac("sha256", SECRET).update(raw).digest("hex");
      received.push({
        event: String(request.headers["x-github-event"]),
        id: String(request.headers["x-github-delivery"]),
        signed: request.headers["x-hub-signature-256"] === `sha256=${digest}`,
        payload: jsonRecord(JSON.parse(raw.toString("utf8"))),
      });
      response.end("{}");
    });
  });
  const origin = await listen(t, server);

  return { received, url: `${origin}/foreman/webhooks` };
}

/** A running fake GitHub with a client that speaks HTTP as one of the synthetic Apps. */
export class GithubHarness {
  readonly github: FakeGithub;
  readonly received: readonly Received[];
  readonly main: string;

  private constructor(
    github: FakeGithub,
    received: readonly Received[],
    main: string,
  ) {
    this.github = github;
    this.received = received;
    this.main = main;
  }

  static async start(
    t: TestContext,
    options: Pick<FakeGithubOptions, "now" | "port"> = {},
  ): Promise<GithubHarness> {
    const root = temporaryDirectory(t);
    const { received, url } = await webhookReceiver(t);
    const github = await FakeGithub.start({
      product: bareRepository(root, "product", {
        "a.txt": "a\n",
        "b.txt": "b\n",
      }),
      evidence: bareRepository(root, "evidence", { "README.md": "evidence\n" }),
      webhook: { url, secret: SECRET },
      requiredChecks: [REVIEW, CI],
      port: 0,
      ...options,
    });

    t.after(() => github.close());

    const main = await github.product.branch("main");
    if (main === null) throw new Error("The product has no main branch");

    return new GithubHarness(github, received, main);
  }

  async rest(
    kind: string,
    [method, path]: readonly [string, string],
    options: {
      body?: object;
      headers?: Record<string, string>;
      /** Replaces the synthetic token. Null sends no credential. */
      authorization?: string | null;
    } = {},
  ): Promise<Reply> {
    const { authorization = `Bearer ${syntheticToken(kind)}` } = options;
    const response = await fetch(`${this.github.origin}${path}`, {
      method,
      redirect: "error",
      headers: {
        ...(authorization === null ? {} : { authorization }),
        ...options.headers,
      },
      body: options.body && JSON.stringify(options.body),
    });
    const bytes = Buffer.from(await response.arrayBuffer());
    const isJson =
      response.headers.get("content-type")?.includes("application/json") ===
        true && bytes.length > 0;
    const parsed: unknown = isJson ? JSON.parse(bytes.toString("utf8")) : null;

    return {
      status: response.status,
      headers: response.headers,
      bytes,
      body: isRecord(parsed) ? parsed : {},
      list: Array.isArray(parsed) ? parsed.filter(isRecord) : [],
    };
  }

  /** Calls the product repository and requires success. */
  async api(
    kind: string,
    [method, path]: readonly [string, string],
    body?: object,
  ): Promise<Reply> {
    const reply = await this.rest(
      kind,
      [method, `/repos/${FIXTURE_REPO}/${path}`],
      { body },
    );
    if (reply.status >= 300)
      throw new Error(`${method} ${path} returned ${String(reply.status)}`);

    return reply;
  }

  /** Reads a pull request as foremand does. */
  async pull(number: number): Promise<Record<string, unknown>> {
    const path = `pulls/${String(number)}`;

    return (await this.api("control_plane_token", ["GET", path])).body;
  }

  async graphql(
    kind: string,
    query: string,
    variables: object = {},
  ): Promise<{
    data: Record<string, unknown>;
    errors: Record<string, unknown>[];
  }> {
    const { body } = await this.rest(kind, ["POST", "/graphql"], {
      body: { query, variables },
    });

    return {
      data: isRecord(body.data) ? body.data : {},
      errors: Array.isArray(body.errors) ? body.errors.filter(isRecord) : [],
    };
  }

  /** Pushes with the mutation of `pair push`. */
  push(
    branch: string,
    expected: string,
    files: Readonly<Record<string, string>>,
  ) {
    return this.graphql(
      "lane_token",
      `mutation CreateCommit($input: CreateCommitOnBranchInput!) {
        createCommitOnBranch(input: $input) { commit { oid url } }
      }`,
      {
        input: {
          branch: {
            repositoryNameWithOwner: FIXTURE_REPO,
            branchName: branch,
          },
          message: { headline: `Change ${branch}` },
          expectedHeadOid: expected,
          fileChanges: {
            additions: Object.entries(files).map(([path, contents]) => ({
              path,
              contents: Buffer.from(contents).toString("base64"),
            })),
          },
        },
      },
    );
  }

  /** Opens a pull request that changes `files` on a new branch from main's first commit. */
  async openPull(
    branch: string,
    files: Readonly<Record<string, string>>,
    body = "",
  ): Promise<{ number: number; head: string; id: string }> {
    const { product } = this.github;
    await product.createBranch(branch, this.main, MAINTAINER);
    await this.push(branch, this.main, files);
    const { body: pull } = await this.api("lane_token", ["POST", "pulls"], {
      title: `Change ${branch}`,
      head: branch,
      base: "main",
      body,
    });

    return {
      number: Number(pull.number),
      head: String(jsonRecord(pull.head).sha),
      id: String(pull.node_id),
    };
  }

  review(number: number, head: string, event: string): Promise<Reply> {
    return this.api(
      "reviewer_token",
      ["POST", `pulls/${String(number)}/reviews`],
      {
        commit_id: head,
        event,
        body: "Synthetic review",
        comments: [],
      },
    );
  }

  /** Completes both required checks: the reviewer's over HTTP and the outside CI in memory. */
  async passChecks(head: string): Promise<void> {
    await this.api("reviewer_token", ["POST", "check-runs"], {
      name: REVIEW,
      head_sha: head,
      status: "completed",
      conclusion: "success",
    });
    await this.github.exclusively(() =>
      this.github.product.createCheck(
        head,
        { name: CI, status: "completed", conclusion: "success" },
        CI_ACTOR,
      ),
    );
  }

  /** Changes auto-merge, or merges, with a mutation that foremand sends. */
  changePull(mutation: string, pullRequestId: string, head?: string) {
    const [definitions, fields] =
      head === undefined
        ? ["$pullRequestId: ID!", "pullRequestId: $pullRequestId"]
        : [
            "$pullRequestId: ID!, $expectedHeadOid: GitObjectID!, $mergeMethod: PullRequestMergeMethod!",
            "pullRequestId: $pullRequestId, expectedHeadOid: $expectedHeadOid, mergeMethod: $mergeMethod",
          ];

    return this.graphql(
      "control_plane_token",
      `mutation(${definitions}) { ${mutation}(input: { ${fields} }) { pullRequest { id updatedAt headRefOid } } }`,
      { pullRequestId, expectedHeadOid: head, mergeMethod: "SQUASH" },
    );
  }
}
