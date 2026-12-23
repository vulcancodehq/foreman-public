/**
 * Stands in for the `gh` that `foreman-relayd` runs, against the loopback fake GitHub only.
 *
 *   relay-gh.ts <origin> <owner/name> <gh argument>...
 *
 * It must stay free of imports from the suite, because the relay account runs a copy of it.
 */
const TOKEN = "foreman-e2e-lane_token";
const ORIGIN_RE = /^http:\/\/127\.0\.0\.1:\d{1,5}$/;

/** Refuses an invocation before any request. The reason never repeats an argument. */
class Refusal extends Error {}

class UpstreamError extends Error {}

const FLAGS: ReadonlyMap<string, readonly string[]> = new Map([
  ["pr create", ["--title", "--body", "--base", "--head", "--draft"]],
  ["pr edit", ["--title", "--body", "--base"]],
  ["pr view", ["--json"]],
  ["pr list", ["--json", "--head", "--state"]],
  ["pr close", []],
  ["repo view", ["--json"]],
  ["api", ["--method", "--field", "--raw-field"]],
]);
const SWITCHES = new Set(["--draft"]);
/** Values of `--field` that `gh` would convert or read from a file. */
const CONVERTED_RE = /^(?:@.*|true|false|null|-?\d+)$/s;

interface ApiRoute {
  method: "GET" | "POST";
  /** Matches what follows `repos/<owner>/<name>`. */
  path: RegExp;
  /** The request needs exactly these fields. */
  fields: readonly string[];
}

const PAGE = String.raw`(?:\?per_page=\d{1,3}(?:&page=\d{1,3})?)?`;
const API_ROUTES: readonly ApiRoute[] = [
  ...[
    "",
    String.raw`/issues/\d+`,
    String.raw`/issues/\d+/comments${PAGE}`,
    String.raw`/pulls/\d+`,
    String.raw`/pulls/\d+/(?:comments|files|reviews)${PAGE}`,
    String.raw`/commits/[0-9a-f]{40}/check-runs${PAGE}`,
  ].map((path) => ({
    method: "GET" as const,
    path: new RegExp(`^${path}$`),
    fields: [],
  })),
  {
    method: "POST",
    path: /^\/(?:issues\/\d+\/comments|pulls\/\d+\/comments\/\d+\/replies)$/,
    fields: ["body"],
  },
];

/** The fields of `gh ... --json`, read from the REST answer. */
const PULL_FIELDS: Readers = new Map(
  Object.entries<Reader>({
    number: ({ number }) => number,
    title: ({ title }) => title,
    body: ({ body }) => body,
    url: ({ html_url }) => html_url,
    isDraft: ({ draft }) => draft,
    state: ({ state, merged }) =>
      merged === true ? "MERGED" : String(state).toUpperCase(),
    headRefName: ({ head }) => record(head).ref,
    headRefOid: ({ head }) => record(head).sha,
    baseRefName: ({ base }) => record(base).ref,
  }),
);
const REPO_FIELDS: Readers = new Map(
  Object.entries<Reader>({
    nameWithOwner: ({ full_name }) => full_name,
    isPrivate: (repo) => repo.private,
    defaultBranchRef: ({ default_branch }) => ({ name: default_branch }),
  }),
);

type Json = Record<string, unknown>;

interface Invocation {
  command: string;
  positionals: string[];
  flags: ReadonlyMap<string, string[]>;
}

interface Target {
  origin: string;
  repo: string;
  token: string;
}

const isJson = (value: unknown): value is Json =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const record = (value: unknown): Json => (isJson(value) ? value : {});

/** The relay passes `--repo` and its value as two arguments, and joins every other flag. */
function withoutRepo(argv: readonly string[], repo: string): string[] {
  const index = argv.indexOf("--repo");
  if (index < 0) return [...argv];
  if (argv[index + 1] !== repo)
    throw new Refusal("the repository is not the fixture");

  return argv.toSpliced(index, 2);
}

function parse(argv: readonly string[], repo: string): Invocation {
  const size = argv[0] === "api" ? 1 : 2;
  const command = argv.slice(0, size).join(" ");
  const allowed = FLAGS.get(command);
  if (!allowed) throw new Refusal("the command is not in the fixture");
  const rest = withoutRepo(argv.slice(size), repo);
  const flags = new Map<string, string[]>();
  for (const argument of rest.filter((entry) => entry.startsWith("-"))) {
    const [flag = "", ...value] = argument.split("=");
    if (!allowed.includes(flag) || SWITCHES.has(flag) !== (value.length === 0))
      throw new Refusal("a flag is not in the fixture");
    flags.set(flag, [...(flags.get(flag) ?? []), value.join("=")]);
  }
  const positionals = rest.filter((entry) => !entry.startsWith("-"));

  return { command, positionals, flags };
}

async function call(
  { origin, repo, token }: Target,
  path: string,
  { method = "GET", body }: { method?: string; body?: Json } = {},
): Promise<unknown> {
  const response = await fetch(`${origin}/repos/${repo}${path}`, {
    method,
    redirect: "error",
    signal: AbortSignal.timeout(30_000),
    headers: { authorization: `Bearer ${token}` },
    body: body && JSON.stringify(body),
  });
  if (!response.ok)
    throw new UpstreamError(
      `the fake GitHub answered ${String(response.status)}`,
    );

  return response.json();
}

type Reader = (source: Json) => unknown;
type Readers = ReadonlyMap<string, Reader>;

/** Resolves `--json` before any request, and returns what reads those fields from an answer. */
function selection(
  invocation: Invocation,
  fields: Readers,
): (source: unknown) => Json {
  const names = (one(invocation, "--json") ?? "").split(",").filter(Boolean);
  if (names.length === 0) throw new Refusal("--json is required");
  const readers = names.map((name) => {
    const read = fields.get(name);
    if (!read) throw new Refusal("a JSON field is not in the fixture");

    return [name, read] as const;
  });

  return (source) =>
    Object.fromEntries(
      readers.map(([name, read]) => [name, read(record(source))]),
    );
}

const one = ({ flags }: Invocation, name: string): string | undefined => {
  const values = flags.get(name) ?? [];
  if (values.length > 1) throw new Refusal("a flag is repeated");

  return values[0];
};

/** Accepts a number or the URL of a pull request in the fixture repository. */
function pullNumber({ positionals }: Invocation, repo: string): string {
  const [selector = "", ...extra] = positionals;
  const prefix = `https://github.com/${repo}/pull/`;
  const number = selector.startsWith(prefix)
    ? selector.slice(prefix.length)
    : selector;
  if (extra.length > 0 || !/^[1-9]\d*$/.test(number))
    throw new Refusal("one pull request number is required");

  return number;
}

function apiPath({ positionals }: Invocation, repo: string): string {
  const [endpoint = "", ...extra] = positionals;
  const prefix = `repos/${repo}`;
  if (extra.length > 0 || !endpoint.startsWith(prefix))
    throw new Refusal("the endpoint is not in the fixture repository");

  return endpoint.slice(prefix.length);
}

function apiField(text: string): readonly [string, string] {
  const [, name, value] = /^(\w+)=(.+)$/s.exec(text) ?? [];
  if (name === undefined || value === undefined)
    throw new Refusal("an API field is malformed");

  return [name, value];
}

/** Reads the request fields and refuses any that is malformed, converted or repeated. */
function apiFields({ flags }: Invocation): Map<string, string> {
  const typed = (flags.get("--field") ?? []).map(apiField);
  if (typed.some(([, value]) => CONVERTED_RE.test(value)))
    throw new Refusal("an API field is malformed");
  const all = [...typed, ...(flags.get("--raw-field") ?? []).map(apiField)];
  const fields = new Map(all);
  if (fields.size !== all.length) throw new Refusal("an API field is repeated");

  return fields;
}

/** Returns the one request that the fixture allows for an invocation of `gh api`. */
function apiRequest(invocation: Invocation, repo: string) {
  const path = apiPath(invocation, repo);
  const fields = apiFields(invocation);
  const method =
    one(invocation, "--method") ?? (fields.size === 0 ? "GET" : "POST");
  const route = API_ROUTES.find(
    (entry) => entry.method === method && entry.path.test(path),
  );
  if (!route) throw new Refusal("the API route is not in the fixture");
  if (
    fields.size !== route.fields.length ||
    !route.fields.every((name) => fields.has(name))
  )
    throw new Refusal("the API fields are not in the fixture");

  return {
    path,
    method,
    body: fields.size === 0 ? undefined : Object.fromEntries(fields),
  };
}

type Command = (invocation: Invocation, target: Target) => Promise<string>;

const COMMANDS: ReadonlyMap<string, Command> = new Map<string, Command>([
  [
    "pr create",
    async (invocation, target) => {
      const [title, base, head] = ["--title", "--base", "--head"].map((name) =>
        one(invocation, name),
      );
      if (invocation.positionals.length > 0 || !title || !base || !head)
        throw new Refusal("a title, a base and a head are required");
      const body = one(invocation, "--body") ?? "";
      const draft = invocation.flags.has("--draft");
      const created = await call(target, "/pulls", {
        method: "POST",
        body: { title, base, head, body, draft },
      });

      return String(record(created).html_url);
    },
  ],
  [
    "pr edit",
    async (invocation, target) => {
      const number = pullNumber(invocation, target.repo);
      const body = Object.fromEntries(
        ["title", "body", "base"].flatMap((name) => {
          const value = one(invocation, `--${name}`);

          return value === undefined ? [] : [[name, value] as const];
        }),
      );
      if (Object.keys(body).length === 0) throw new Refusal("nothing to edit");
      const edited = await call(target, `/pulls/${number}`, {
        method: "PATCH",
        body,
      });

      return String(record(edited).html_url);
    },
  ],
  [
    "pr close",
    async (invocation, target) => {
      const number = pullNumber(invocation, target.repo);
      await call(target, `/pulls/${number}`, {
        method: "PATCH",
        body: { state: "closed" },
      });

      return `Closed pull request #${number}`;
    },
  ],
  [
    "pr view",
    async (invocation, target) => {
      const number = pullNumber(invocation, target.repo);
      const select = selection(invocation, PULL_FIELDS);

      return JSON.stringify(select(await call(target, `/pulls/${number}`)));
    },
  ],
  [
    "pr list",
    async (invocation, target) => {
      if (invocation.positionals.length > 0)
        throw new Refusal("pr list accepts only flags");
      const select = selection(invocation, PULL_FIELDS);
      const query = new URLSearchParams({
        state: one(invocation, "--state") ?? "open",
        per_page: "100",
      });
      const head = one(invocation, "--head");
      if (head !== undefined) query.set("head", `:${head}`);
      const pulls = await call(target, `/pulls?${query.toString()}`);

      return JSON.stringify((Array.isArray(pulls) ? pulls : []).map(select));
    },
  ],
  [
    "repo view",
    async (invocation, target) => {
      if (invocation.positionals.join() !== target.repo)
        throw new Refusal("the repository is not the fixture");
      const select = selection(invocation, REPO_FIELDS);

      return JSON.stringify(select(await call(target, "")));
    },
  ],
  [
    "api",
    async (invocation, target) => {
      const { path, ...request } = apiRequest(invocation, target.repo);

      return JSON.stringify(await call(target, path, request));
    },
  ],
]);

interface GhResult {
  code: 0 | 1 | 2;
  stdout: string;
  stderr: string;
}

function dispatch(
  [origin = "", repo = "", ...argv]: readonly string[],
  token: string | undefined,
): Promise<string> {
  if (!ORIGIN_RE.test(origin) || !/^[\w.-]+\/[\w.-]+$/.test(repo))
    throw new Refusal("a loopback origin and a repository are required");
  if (token !== TOKEN) throw new Refusal("the lane token is not synthetic");
  const invocation = parse(argv, repo);
  const command = COMMANDS.get(invocation.command);
  if (!command) throw new Refusal("the command is not in the fixture");

  return command(invocation, { origin, repo, token });
}

/** Exits with 2 for an invocation that the fixture refuses, and with 1 when GitHub refuses it. */
export async function runRelayGh(
  argv: readonly string[],
  token: string | undefined,
): Promise<GhResult> {
  try {
    return { code: 0, stdout: `${await dispatch(argv, token)}\n`, stderr: "" };
  } catch (error) {
    const isKnown = error instanceof Refusal || error instanceof UpstreamError;
    const reason = isKnown ? error.message : "the request failed";

    return {
      code: error instanceof Refusal ? 2 : 1,
      stdout: "",
      stderr: `relay-gh: ${reason}\n`,
    };
  }
}

if (import.meta.main) {
  const result = await runRelayGh(process.argv.slice(2), process.env.GH_TOKEN);
  process.stdout.write(result.stdout);
  process.stderr.write(result.stderr);
  process.exitCode = result.code;
}
