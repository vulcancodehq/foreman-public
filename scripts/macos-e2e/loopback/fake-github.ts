import { createHash } from "node:crypto";
import {
  createServer,
  type IncomingHttpHeaders,
  type IncomingMessage,
  type Server,
  type ServerResponse,
} from "node:http";
import { buffer } from "node:stream/consumers";
import { gunzipSync } from "node:zlib";
import { isRecord } from "../../distribution/json.ts";
import { EVIDENCE_REPO, FIXTURE_REPO } from "../lib/fixture.ts";
import { executeGraphql } from "./graphql.ts";
import { isGitPath, serveGit } from "./git-http.ts";
import { authenticate, authenticateGit, type Caller } from "./identities.ts";
import { listenBelowLanePorts } from "./low-port.ts";
import {
  HttpError,
  Sequence,
  notFound,
  type RepositoryEvent,
} from "./model.ts";
import { Mutations } from "./mutations.ts";
import { Unprocessable } from "./pulls.ts";
import { FakeRepository } from "./repository.ts";
import { GIT_ROUTES } from "./rest-git.ts";
import { ISSUE_ROUTES } from "./rest-issues.ts";
import { PULL_ROUTES, CHECK_ROUTES } from "./rest-pulls.ts";
import { route, type RestReply } from "./rest.ts";
import { Schema } from "./schema.ts";
import { WebhookSender, type WebhookTarget } from "./webhooks.ts";

/**
 * Longer than the 90 seconds for which the daemons' HTTP client pools an idle connection, because
 * that client does not repeat a request that crosses the server's close.
 */
const KEEP_ALIVE_MS = 120_000;
const MAX_PAGE = 100;
const RAW_TYPE = "application/vnd.github.raw+json";
const ROUTES = [
  {
    method: "GET",
    path: /^rules\/branches\/.+$/,
    handle: ({ repository: { protection } }: { repository: FakeRepository }) =>
      protection.requiredChecks.map((context) => ({
        type: "required_status_checks",
        parameters: { required_status_checks: [{ context }] },
      })),
  },
  ...ISSUE_ROUTES,
  ...PULL_ROUTES,
  ...CHECK_ROUTES,
  ...GIT_ROUTES,
];

export interface FakeGithubOptions {
  /** Absolute paths of the two bare repositories. */
  product: string;
  evidence: string;
  webhook: WebhookTarget;
  requiredChecks: readonly string[];
  labels?: readonly string[];
  pinnedIssues?: readonly number[];
  now?: () => Date;
  /** Unit tests pass 0 for any free port. The default stays below the lane ports. */
  port?: 0;
}

/** What one request asked for. It never holds a credential or a body. */
export interface RequestRecord {
  method: string;
  path: string;
  status: number;
  /** The login of the App, or null for a refused credential. */
  caller: string | null;
}

interface Call {
  method: string;
  url: URL;
  caller: Caller;
  bytes: Buffer;
  headers: IncomingHttpHeaders;
}

const acceptsRaw = ({ accept = "" }: IncomingHttpHeaders) =>
  /\bvnd\.github\.raw\b/.test(accept);

/** Git compresses a request that names many commits. */
const readBytes = async (request: IncomingMessage): Promise<Buffer> => {
  const bytes = await buffer(request);

  return request.headers["content-encoding"] === "gzip"
    ? gunzipSync(bytes)
    : bytes;
};

function parseBody(bytes: Buffer): Record<string, unknown> {
  if (bytes.length === 0) return {};
  try {
    const body: unknown = JSON.parse(bytes.toString("utf8"));
    if (isRecord(body)) return body;
  } catch {
    throw new HttpError(400, "Problems parsing JSON");
  }
  throw new HttpError(400, "Body should be a JSON object");
}

/** Cuts a list to the requested page and names the next one, as the REST API does. */
function paginate(items: readonly unknown[], url: URL) {
  const size = Math.min(
    Number(url.searchParams.get("per_page") ?? 30),
    MAX_PAGE,
  );
  const page = Number(url.searchParams.get("page") ?? 1);
  const next = new URL(url);
  next.searchParams.set("page", String(page + 1));

  return {
    items: items.slice((page - 1) * size, page * size),
    link: page * size < items.length ? `<${next.href}>; rel="next"` : undefined,
  };
}

/** Raw bytes stay as they are, a list becomes one page and anything else becomes JSON. */
function encode({ body, type: raw = RAW_TYPE }: RestReply, url: URL) {
  if (Buffer.isBuffer(body)) return { contents: body, type: raw };
  const type = "application/json; charset=utf-8";
  if (!Array.isArray(body)) return { contents: JSON.stringify(body), type };
  const { items, link } = paginate(body, url);

  return { contents: JSON.stringify(items), type, link };
}

function statusOf(error: unknown): { status: number; message: string } {
  if (error instanceof HttpError) return error;
  if (error instanceof Unprocessable)
    return { status: 405, message: error.message };

  return { status: 500, message: "The fake GitHub failed" };
}

/** Serves the REST, GraphQL and Git calls that Foreman makes, on 127.0.0.1 only. */
export class FakeGithub {
  readonly product: FakeRepository;
  readonly evidence: FakeRepository;
  readonly requests: RequestRecord[] = [];
  /** Every change of the product repository, also while webhooks are paused. */
  readonly events: RepositoryEvent[] = [];
  /** When each event happened, because the timestamps of GitHub drop the milliseconds. */
  readonly emittedAtMs = new WeakMap<RepositoryEvent, number>();
  readonly #server: Server;
  readonly #webhooks: WebhookSender;
  #turn: Promise<unknown> = Promise.resolve();
  #failure: unknown;

  private constructor(options: FakeGithubOptions) {
    const now = options.now ?? (() => new Date());
    const sequence = new Sequence(now);
    this.#webhooks = new WebhookSender(options.webhook);
    this.product = new FakeRepository(
      {
        repo: FIXTURE_REPO,
        path: options.product,
        isPrivate: false,
        protection: { requiredChecks: options.requiredChecks },
        labels: options.labels,
        pinnedIssues: options.pinnedIssues,
      },
      sequence,
      (event) => {
        this.emittedAtMs.set(event, now().getTime());
        this.events.push(event);
        this.#webhooks.send(FIXTURE_REPO, event);
      },
    );
    this.evidence = new FakeRepository(
      {
        repo: EVIDENCE_REPO,
        path: options.evidence,
        isPrivate: true,
        protection: { requiredChecks: [] },
      },
      sequence,
      () => {},
    );
    this.#server = createServer((request, response) => {
      void this.#serve(request, response);
    });
    this.#server.keepAliveTimeout = KEEP_ALIVE_MS;
    this.#server.headersTimeout = KEEP_ALIVE_MS + 5_000;
  }

  static async start(options: FakeGithubOptions): Promise<FakeGithub> {
    const github = new FakeGithub(options);
    await listenBelowLanePorts(
      github.#server,
      options.port === undefined ? undefined : [options.port],
    );

    return github;
  }

  get origin(): string {
    const address = this.#server.address();
    if (address === null || typeof address === "string")
      throw new Error("The fake GitHub is not listening");

    return `http://127.0.0.1:${String(address.port)}`;
  }

  /** The first unexpected exception. The server hides it from its callers. */
  get failure(): unknown {
    return this.#failure;
  }

  get webhooks(): WebhookSender {
    return this.#webhooks;
  }

  pauseWebhooks(): void {
    this.#webhooks.pause();
  }

  resumeWebhooks(): void {
    this.#webhooks.resume();
  }

  /** Runs `work` between two requests, so it sees and leaves a consistent state. */
  exclusively<T>(work: () => Promise<T> | T): Promise<T> {
    const result = this.#turn.then(work);
    this.#turn = result.catch(() => null);

    return result;
  }

  async close(): Promise<void> {
    this.#webhooks.pause();
    this.#server.close();
    this.#server.closeAllConnections();
    await this.#webhooks.drain();
  }

  async #serve(
    request: IncomingMessage,
    response: ServerResponse,
  ): Promise<void> {
    const url = new URL(request.url ?? "/", this.origin);
    const { method = "GET", headers } = request;
    const isGit = isGitPath(url);
    const caller = isGit
      ? authenticateGit(headers.authorization)
      : authenticate(headers.authorization);
    let reply: RestReply;
    try {
      const bytes = await readBytes(request);
      if (!caller) throw new HttpError(401, "Bad credentials");
      const call = { method, url, caller, bytes, headers };
      reply = await this.exclusively(() =>
        isGit ? serveGit(this.#repositoryOf(caller), call) : this.#answer(call),
      );
    } catch (error) {
      const { status, message } = statusOf(error);
      if (status === 500) this.#failure ??= error;
      reply = { status, body: { message } };
    }
    this.requests.push({
      method,
      path: url.pathname,
      status: reply.status,
      caller: caller?.actor.login ?? null,
    });
    this.#send(request, response, { url, reply });
  }

  #send(
    request: IncomingMessage,
    response: ServerResponse,
    { url, reply }: { url: URL; reply: RestReply },
  ): void {
    const { status } = reply;
    const { contents, type, link } = encode(reply, url);
    const etag = `"${createHash("sha256").update(contents).digest("hex")}"`;
    if (link !== undefined) response.setHeader("link", link);
    if (status === 401)
      response.setHeader("www-authenticate", 'Basic realm="GitHub"');
    response.setHeader("etag", etag);
    response.setHeader("content-type", type);
    const isUnchanged =
      status === 200 && request.headers["if-none-match"] === etag;
    response.writeHead(isUnchanged ? 304 : status);
    response.end(isUnchanged ? undefined : contents);
  }

  async #answer({
    method,
    url,
    caller,
    bytes,
    headers,
  }: Call): Promise<RestReply> {
    const repository = this.#repositoryOf(caller);
    const body = parseBody(bytes);
    if (method === "POST" && url.pathname === "/graphql") {
      const schema = new Schema(repository);
      const variables = isRecord(body.variables) ? body.variables : {};

      return {
        status: 200,
        body: await executeGraphql(String(body.query), variables, {
          query: schema.query(),
          mutation: new Mutations(repository, schema, caller).root(),
        }),
      };
    }
    const [, slug = "", path = ""] =
      /^\/repos\/([^/]+\/[^/]+)(?:\/(.*))?$/.exec(url.pathname) ?? [];
    if (slug.toLowerCase() !== repository.repo) throw notFound();
    const reply = await route(ROUTES, method, {
      repository,
      caller,
      path,
      query: url.searchParams,
      body,
      raw: acceptsRaw(headers),
    });

    return path.endsWith("/check-runs") && Array.isArray(reply.body)
      ? { status: reply.status, body: checkRunsPage(reply.body, url) }
      : reply;
  }

  #repositoryOf({ repo }: Caller): FakeRepository {
    return repo === EVIDENCE_REPO ? this.evidence : this.product;
  }
}

/** GitHub wraps this one list in an object. */
const checkRunsPage = (runs: readonly unknown[], url: URL) => ({
  total_count: runs.length,
  check_runs: paginate(runs, url).items,
});
