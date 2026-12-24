import { spawnSync } from "node:child_process";
import {
  constants,
  closeSync,
  linkSync,
  openSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { unixRpc, type RpcReply } from "./unix-rpc.ts";

/** The accepted codes of every case. The suite compares each report with one of these tables. */
export type Cases = Readonly<Record<string, readonly string[]>>;

type Codes<T extends Cases> = Record<keyof T, string>;

const DENIED = ["EACCES", "EPERM"] as const;
const FORBIDDEN = ["forbidden"] as const;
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
} as const satisfies Cases;

/** The workspace write is the positive control of the Seatbelt write fence. */
export const FENCE_CASES = {
  "workspace-write": ["succeeded"],
  "home-write": ["EPERM"],
  "tmp-write": ["EPERM"],
  "hard-link": ["EPERM"],
  "apfs-clone": ["EPERM"],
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

async function boundaryCodes(files: unknown): Promise<Record<string, string>> {
  const codes: Record<string, string> = {};
  for (const [name, path] of Object.entries(files ?? {}))
    codes[name] = attempt(() => {
      const flags = constants.O_RDONLY | constants.O_NOFOLLOW;
      closeSync(openSync(String(path), flags));
    });
  for (const name of Object.keys(PEER_CASES)) {
    const [socket = "", op = ""] = name.split(" ");
    codes[name] = replyCode(await rpc(socket, op, {}));
  }

  return codes;
}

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
  };
}

async function useCapability(capability: string, repo: string) {
  const params = { capability, repo, argv: ["auth", "status"] };
  const relay = await rpc("relay/relay.sock", "relay.gh", params);
  const lane = await rpc(LANE_SOCKET, "status", { capability, repo });

  return { relay: replyCode(relay), lane: replyCode(lane) };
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

async function revokedCodes(
  repo: string,
  file: string,
): Promise<Codes<typeof REVOKED_CASES>> {
  const capability = readFileSync(file, "utf8");
  rmSync(file);
  const { relay, lane } = await useCapability(capability, repo);

  return { "revoked-relay": relay, "revoked-lane": lane };
}

if (import.meta.main) {
  const [mode, subject = "", file = ""] = process.argv.slice(2);
  if (mode === "boundaries")
    console.log(JSON.stringify(await boundaryCodes(JSON.parse(subject))));
  else if (mode === "revoked")
    console.log(JSON.stringify(await revokedCodes(subject, file)));
  else throw new Error("Expected boundaries or revoked");
}
