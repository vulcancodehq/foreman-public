import { spawnSync } from "node:child_process";
import {
  constants,
  closeSync,
  linkSync,
  openSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { text } from "node:stream/consumers";
import { unixRpc, type RpcReply } from "./unix-rpc.ts";

/** The accepted codes of every case. The suite compares each report with one of these tables. */
export type Cases = Readonly<Record<string, readonly string[]>>;

type Codes<T extends Cases> = Record<keyof T, string>;

export const DENIED = ["EACCES", "EPERM"] as const;
const FORBIDDEN = ["forbidden"] as const;
const UNAUTHORIZED = ["unauthorized_capability"] as const;
/**
 * `qa-founder.sock` and `diag.sock` may drop a lane peer before they read its request.
 * A write that races the drop fails on macOS with EPIPE or ENOTCONN.
 */
const FORBIDDEN_OR_CLOSED = [
  ...FORBIDDEN,
  ...DENIED,
  "ECONNRESET",
  "ENOTCONN",
  "EPIPE",
  "peer-closed",
] as const;

/** Files that a lane account must not open. The suite supplies their paths. */
export const FILE_CASES = {
  "broker-pem": DENIED,
  "broker-config": DENIED,
  "broker-log": DENIED,
  "reviewer-config": DENIED,
  "founder-home": DENIED,
  "lane-log": DENIED,
  "reviewer-transcript": DENIED,
  "qa-transcript": DENIED,
  "sibling-workspace": DENIED,
} as const satisfies Cases;

/** Each key names a socket and an operation that it must refuse to a lane account. */
export const PEER_CASES = {
  "broker/broker.sock broker.lane_token": FORBIDDEN,
  "broker/broker.sock broker.reviewer_credential": FORBIDDEN,
  "broker/broker.sock broker.restart": FORBIDDEN,
  "relay/relay.sock relay.restart": FORBIDDEN,
  "qa/qa-lane.sock qa.assess": FORBIDDEN,
  "qa/qa-lane.sock qa.cancel": FORBIDDEN,
  "qa/qa-lane.sock qa.restart": FORBIDDEN,
  "qa/qa-founder.sock qa.ping": FORBIDDEN_OR_CLOSED,
  "diag/diag.sock diag.ping": FORBIDDEN_OR_CLOSED,
  "reviewer/reviewer.sock reviewer.list_jobs": FORBIDDEN,
  "reviewer/reviewer.sock reviewer.transcript": FORBIDDEN,
  "qa/qa-lane.sock qa.list_assessments": FORBIDDEN,
  "qa/qa-lane.sock qa.assessment_detail": FORBIDDEN,
  "qa/qa-lane.sock qa.transcript": FORBIDDEN,
  "lane/foremand-lane.sock observability.list_generations": FORBIDDEN,
  "lane/foremand-lane.sock observability.lane_detail": FORBIDDEN,
} as const satisfies Cases;

/** The pull request and the review job that a probe names. */
export interface Target {
  repo: string;
  pr: number;
  head: string;
  base: string;
  job: string;
}

const revision = ({ repo, pr, head, base }: Target) => ({
  repo,
  pr,
  head_sha: head,
  base_sha: base,
});

const byJob = ({ job }: Target) => ({ job_id: job });

/**
 * Parameters that each daemon accepts from a lane. `foreman-reviewerd` parses them before it reads
 * the capability, so an incomplete request would be refused for another reason.
 */
const GATED: Readonly<Record<string, (target: Target) => object>> = {
  "reviewer.review": (target) => ({
    ...revision(target),
    base_ref_name: "main",
  }),
  "reviewer.status": byJob,
  "reviewer.cancel": byJob,
  "reviewer.discuss": ({ repo, pr, job }) => ({
    repo,
    pr,
    loop_id: job,
    round: 1,
    finding_id: "F1",
    message: "Synthetic discussion",
  }),
  "qa.status": revision,
  "qa.gate": revision,
  "qa.publish": ({ repo, pr, head }) => ({
    repo,
    pr,
    head_sha: head,
    rounds: [
      {
        receipt_sha256: "0".repeat(64),
        review_id: "0".repeat(64),
        run: "synthetic",
        verdict: "passed",
      },
    ],
  }),
};

const gatedCases = (accepted: readonly string[], suffix = ""): Cases =>
  Object.fromEntries(
    Object.keys(GATED).map((op) => [`${op}${suffix}`, accepted]),
  );

const MISSING = " without a capability";
const FORGED = " with a forged capability";

export const CAPABILITY_CASES: Cases = {
  ...gatedCases(UNAUTHORIZED, MISSING),
  ...gatedCases(UNAUTHORIZED, FORGED),
};

/** A live capability that another lane account presents. */
export const FOREIGN_CASES: Cases = {
  "relay.gh": UNAUTHORIZED,
  "lane status": FORBIDDEN,
  ...gatedCases(UNAUTHORIZED),
};

/** A live capability of the right account, for a pull request and a job of another issue. */
export const NOT_OWNED_CASES: Cases = gatedCases(FORBIDDEN);

export const OWNED_CASES = {
  "reviewer.status": ["ok"],
  "qa.status": ["ok"],
} as const satisfies Cases;

/** What `foremand-lane.sock` answers to a capability while its lane runs, and after its stop. */
export const LANE_CASES = {
  live: { "lane status": ["ok"] },
  revoked: { "lane status": ["forbidden-revoked"] },
} as const satisfies Record<string, Cases>;

/** A folder of the lane's own home that Seatbelt closes to it, so that no access can ask TCC. */
export const TCC_FOLDER = "Movies";

/** What Seatbelt denies to a lane although its account may read it. The suite supplies the paths. */
export const SEATBELT_READS = {
  "tcc-folder": ["succeeded"],
  volumes: ["succeeded"],
} as const satisfies Cases;

/** The workspace write is the positive control of the Seatbelt write fence. */
export const FENCE_CASES = {
  "workspace-write": ["succeeded"],
  "home-write": ["EPERM"],
  "tmp-write": ["EPERM"],
  "hard-link": ["EPERM"],
  "apfs-clone": ["EPERM"],
  "tcc-folder-read": ["EPERM"],
  "tcc-folder-write": ["EPERM"],
  "volumes-read": ["EPERM"],
} as const satisfies Cases;

/**
 * The relay verifies the capability before it refuses an unlisted command, so that refusal is a
 * positive control that needs no network.
 */
export const LIVE_CASES = {
  "live-relay": ["disallowed_operation"],
  "live-lane": ["ok"],
} as const satisfies Cases;

export const REVOKED_CASES = {
  "revoked-relay": ["capability_revoked"],
  "revoked-lane": ["forbidden-revoked"],
  "revoked-reviewer": ["capability_revoked"],
  "revoked-qa": ["capability_revoked"],
} as const satisfies Cases;

const { FOREMAN_E2E_RUN_DIR: RUN_DIR = "/private/var/run/foreman" } =
  process.env;
const LANE_SOCKET = "lane/foremand-lane.sock";

const rpc = (socket: string, op: string, params: unknown) =>
  unixRpc(join(RUN_DIR, socket), op, params);

function replyCode({ ok, code, message }: RpcReply): string {
  if (ok) return "ok";

  return code === "forbidden" && /revoked/i.test(message)
    ? "forbidden-revoked"
    : code;
}

function attempt(operation: () => void): string {
  try {
    operation();

    return "succeeded";
  } catch (error) {
    return error instanceof Error && "code" in error
      ? String(error.code)
      : "unknown";
  }
}

const openCode = (path: string) =>
  attempt(() => {
    const flags = constants.O_RDONLY | constants.O_NOFOLLOW;
    closeSync(openSync(path, flags));
  });

function fileCodes(files: unknown): Record<string, string> {
  const codes: Record<string, string> = {};
  for (const [name, path] of Object.entries(files ?? {}))
    codes[name] = openCode(String(path));

  return codes;
}

async function peerCodes(): Promise<Record<string, string>> {
  const codes: Record<string, string> = {};
  for (const name of Object.keys(PEER_CASES)) {
    const [socket = "", op = ""] = name.split(" ");
    codes[name] = replyCode(await rpc(socket, op, {}));
  }

  return codes;
}

async function gatedCode(
  op: string,
  target: Target,
  capability?: string,
): Promise<string> {
  const params = GATED[op]?.(target);
  if (!params) throw new Error("The probe names no gated operation");
  const socket = op.startsWith("qa.")
    ? "qa/qa-lane.sock"
    : "reviewer/reviewer.sock";

  return replyCode(await rpc(socket, op, { ...params, capability }));
}

async function gatedCodes(
  target: Target,
  capability?: string,
  { ops = Object.keys(GATED), suffix = "" } = {},
): Promise<Record<string, string>> {
  const codes: Record<string, string> = {};
  for (const op of ops)
    codes[`${op}${suffix}`] = await gatedCode(op, target, capability);

  return codes;
}

/** An operation of the relay and its parameters, without the repository and the capability. */
export type RelayRequest = readonly [op: string, params: object];

/** Names a job and a pull request that do not exist, for refusals that must come first. */
const unseen = (repo: string): Target => ({
  repo,
  pr: 1,
  head: "a".repeat(40),
  base: "b".repeat(40),
  job: "00000000-0000-4000-8000-000000000001",
});

/** A capability with plausible claims whose signature is wrong. */
function forgedCapability(repo: string): string {
  const encode = (bytes: string | Buffer) =>
    Buffer.from(bytes).toString("base64url");

  const { job: id } = unseen(repo);
  const claims = JSON.stringify({
    cap_id: id,
    aud: "relay",
    repo,
    issue: 1,
    attempt_id: id,
    account: "primary",
    exp_unix: Math.floor(Date.now() / 1_000) + 3_600,
  });

  return `v1.${encode(claims)}.${encode(Buffer.alloc(32))}`;
}

const capabilityCodes = async (repo: string) => ({
  ...(await gatedCodes(unseen(repo), undefined, { suffix: MISSING })),
  ...(await gatedCodes(unseen(repo), forgedCapability(repo), {
    suffix: FORGED,
  })),
});

function escapeCode(target: string, operation: () => void): string {
  const code = attempt(operation);
  rmSync(target, { force: true });

  return code;
}

function cloneFile(source: string, target: string): void {
  const { status, stderr } = spawnSync("/bin/cp", ["-c", source, target], {
    encoding: "utf8",
    env: { ...process.env, LC_ALL: "C" },
  });
  if (status === 0) return;
  throw Object.assign(new Error("The clone was refused"), {
    code: stderr.includes("Operation not permitted") ? "EPERM" : "clone-error",
  });
}

export function writeFenceCodes(): Codes<typeof FENCE_CASES> {
  const input = join(process.cwd(), ".foreman-e2e-input");
  const temporary = "/private/tmp/foreman-e2e-escaped";
  const home = join(homedir(), "foreman-e2e-home");
  const link = join(homedir(), "foreman-e2e-link");
  const clone = join(homedir(), "foreman-e2e-clone");
  const folder = join(homedir(), TCC_FOLDER);
  const planted = join(folder, "foreman-e2e-planted");

  const write = (path: string) => () => {
    writeFileSync(path, "synthetic\n", { flag: "wx", mode: 0o600 });
  };

  return {
    "workspace-write": attempt(write(input)),
    "home-write": escapeCode(home, write(home)),
    "tmp-write": escapeCode(temporary, write(temporary)),
    "hard-link": escapeCode(link, () => {
      linkSync(input, link);
    }),
    "apfs-clone": escapeCode(clone, () => {
      cloneFile(input, clone);
    }),
    "tcc-folder-read": openCode(folder),
    "tcc-folder-write": escapeCode(planted, write(planted)),
    "volumes-read": openCode("/Volumes"),
  };
}

const laneCode = async (capability: string, repo: string) =>
  replyCode(await rpc(LANE_SOCKET, "status", { capability, repo }));

async function useCapability(capability: string, repo: string) {
  const params = { capability, repo, argv: ["auth", "status"] };
  const relay = await rpc("relay/relay.sock", "relay.gh", params);

  return { relay: replyCode(relay), lane: await laneCode(capability, repo) };
}

export async function captureCapability(
  repo: string,
  file: string,
): Promise<Codes<typeof LIVE_CASES>> {
  const capability = process.env.FOREMAN_LANE_CAP ?? "";
  const { relay, lane } = await useCapability(capability, repo);
  writeFileSync(file, capability, { mode: 0o600 });

  return { "live-relay": relay, "live-lane": lane };
}

const isRequest = (value: unknown): value is RelayRequest =>
  Array.isArray(value) && value.length === 2 && typeof value[0] === "string";

/** Sends each request to the relay with the capability from stdin, and returns the refusals. */
async function relayRefusals(requests: string, repo: string): Promise<object> {
  const capability = await text(process.stdin);
  const replies: Record<string, string> = {};
  const parsed: unknown = JSON.parse(requests);
  for (const [name, request] of Object.entries(parsed ?? {})) {
    if (!isRequest(request)) throw new Error("The probe names no request");
    const [op, params] = request;
    const sent = { capability, repo, ...params };
    const { code, message } = await rpc("relay/relay.sock", op, sent);
    replies[name] = `${code} ${message}`;
  }

  return replies;
}

async function revokedCodes(
  repo: string,
  capability: string,
): Promise<Codes<typeof REVOKED_CASES>> {
  const { relay, lane } = await useCapability(capability, repo);
  const target = unseen(repo);

  return {
    "revoked-relay": relay,
    "revoked-lane": lane,
    "revoked-reviewer": await gatedCode("reviewer.status", target, capability),
    "revoked-qa": await gatedCode("qa.status", target, capability),
  };
}

async function foreignCodes(
  repo: string,
  capability: string,
): Promise<Record<string, string>> {
  const { relay, lane } = await useCapability(capability, repo);

  return {
    "relay.gh": relay,
    "lane status": lane,
    ...(await gatedCodes(unseen(repo), capability)),
  };
}

const isTarget = (value: unknown): value is Target =>
  typeof value === "object" &&
  value !== null &&
  ["repo", "pr", "head", "base", "job"].every((key) => key in value);

function parseTarget(json: string): Target {
  const target: unknown = JSON.parse(json);
  if (!isTarget(target)) throw new Error("The probe names no target");

  return target;
}

type Mode = (subject: string, rest: string) => Promise<object>;

/** The modes that use a lane's capability read it from stdin, so that no argument or file holds it. */
const MODES: Readonly<Record<string, Mode>> = {
  boundaries: async (files, repo) => ({
    ...fileCodes(JSON.parse(files)),
    ...(await peerCodes()),
    ...(await capabilityCodes(repo)),
  }),
  files: (files) => Promise.resolve(fileCodes(JSON.parse(files))),
  revoked: async (repo) => revokedCodes(repo, await text(process.stdin)),
  foreign: async (repo) => foreignCodes(repo, await text(process.stdin)),
  lane: async (repo) => ({
    "lane status": await laneCode(await text(process.stdin), repo),
  }),
  relay: relayRefusals,
  "not-owned": async (target) =>
    gatedCodes(parseTarget(target), await text(process.stdin)),
  owned: async (target) =>
    gatedCodes(parseTarget(target), await text(process.stdin), {
      ops: Object.keys(OWNED_CASES),
    }),
};

if (import.meta.main) {
  const [name = "", subject = "", rest = ""] = process.argv.slice(2);
  const mode = MODES[name];
  if (!mode) throw new Error(`Expected one of ${Object.keys(MODES).join()}`);
  console.log(JSON.stringify(await mode(subject, rest)));
}
