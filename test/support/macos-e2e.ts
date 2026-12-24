import { ChildProcess } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import type { TestContext } from "node:test";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { PEER_CASES } from "../../scripts/macos-e2e/drivers/isolation-probes.ts";
import { USERS } from "../../scripts/macos-e2e/lib/accounts.ts";
import {
  CommandFailure,
  PublicFailure,
} from "../../scripts/macos-e2e/lib/failure.ts";
import { writeGhFixture } from "../../scripts/macos-e2e/lib/fake-gh.ts";
import { FIXTURE_REPO } from "../../scripts/macos-e2e/lib/fixture.ts";
import {
  OPT_IN,
  type HostFacts,
} from "../../scripts/macos-e2e/lib/host-guard.ts";
import type {
  EgressProbe,
  RootCommand,
} from "../../scripts/macos-e2e/lib/offline-fence.ts";
import {
  offlineRules,
  ruleText,
  type RuleKind,
} from "../../scripts/macos-e2e/lib/packet-filter.ts";
import { releaseAssets } from "../../scripts/macos-e2e/lib/prepared.ts";
import {
  run,
  type Clock,
  type Execution,
  type Executor,
} from "../../scripts/macos-e2e/lib/process.ts";
import {
  emptySummary,
  type RunSummary,
} from "../../scripts/macos-e2e/lib/summary.ts";
import type { Fields } from "../../scripts/packaging/json-fields.ts";
import { sha256 } from "../../scripts/packaging/reviewed-notices.ts";

export const HOST_UIDS = new Map(
  Object.values(USERS).map((user, index) => [user, 701 + index]),
);

export const COVERED_BY: Record<EgressProbe, RuleKind> = {
  ipv4: "inet tcp",
  ipv6: "inet6 tcp",
  "dns-udp": "inet udp",
  "dns-udp6": "inet6 udp",
  "dns-tcp": "inet tcp",
  redirect: "inet tcp",
  proxy: "inet tcp",
  "loopback-tcp": "lo0 tcp",
  "loopback-udp": "lo0 udp",
};

export const LANE_UID = 701;
export const SERVICE_UID = 702;
export const UIDS = { lanes: [LANE_UID], services: [SERVICE_UID] };
export const EXPECTED = {
  scenarios: ["first", "second"],
  accounts: ["foreman-broker", "foreman-lane"],
};

export function temporaryDirectory(t: TestContext): string {
  const directory = mkdtempSync(join(tmpdir(), "foreman-macos-e2e-"));

  t.after(() => {
    rmSync(directory, { recursive: true, force: true });
  });

  return directory;
}

export function disposableHost(overrides: Partial<HostFacts> = {}): HostFacts {
  return {
    platform: "darwin",
    arch: "arm64",
    uid: 502,
    env: {
      GITHUB_ACTIONS: "true",
      RUNNER_ENVIRONMENT: "github-hosted",
      [OPT_IN]: "1",
    },
    macosVersion: () => "15.7\n",
    passwordlessSudo: () => true,
    guiDomain: () => true,
    ...overrides,
  };
}

/** Serves releases whose archives hold only their own names. */
export function ghFixture(t: TestContext, versions: readonly string[]): string {
  const fixture = temporaryDirectory(t);
  for (const version of versions) {
    const directory = join(fixture, "releases", `v${version}`);
    mkdirSync(directory, { recursive: true });
    for (const name of releaseAssets(version).all) {
      const archive = name.replace(/\.sha256$/, "");
      writeFileSync(
        join(directory, name),
        name === archive ? name : `${sha256(archive)}  ${archive}\n`,
      );
    }
  }
  writeGhFixture(fixture, FIXTURE_REPO);

  return fixture;
}

/** What `route` prints when the kernel refuses a change. It still exits with 0. */
const ROUTE_REFUSED =
  "\nroute: writing to routing socket: Network is unreachable\n";

/** Answers `pfctl`, `ifconfig` and `route` from memory with one counter for each loaded rule. */
export class FakePacketFilter {
  readonly commands: string[] = [];
  readonly counters = new Map(offlineRules(UIDS).map((rule) => [rule, 0]));
  /** The IPv6 addresses of `lo0`. */
  loopback = new Set(["::1", "fe80::1%lo0"]);
  ipv6Route = false;
  failOn = "";

  block(kind: RuleKind, uid: number, packets = 1): void {
    const rule = ruleText(kind, uid);
    this.counters.set(rule, (this.counters.get(rule) ?? 0) + packets);
  }

  rules(): string {
    return [
      "No ALTQ support in kernel",
      "ALTQ related functions disabled",
      ...[...this.counters].flatMap(([rule, packets]) => [
        rule,
        `  [ Evaluations: 4311      Packets: ${String(packets).padEnd(8)}  Bytes: ${String(packets * 64).padEnd(10)}  States: 0     ]`,
        "  [ Inserted: uid 0 pid 4242 ]",
      ]),
      "",
    ].join("\n");
  }

  readonly run: RootCommand = (program, args) => {
    const command = `${program} ${args.join(" ")}`;
    this.commands.push(command);
    if (this.failOn && command.includes(this.failOn))
      return program === "/sbin/route"
        ? Promise.resolve(ROUTE_REFUSED)
        : Promise.reject(new Error("the command failed"));
    if (args.includes("-E"))
      return Promise.resolve("No ALTQ support\npf enabled\nToken : 987654\n");
    if (args.includes("-vs")) return Promise.resolve(this.rules());
    if (program === "/sbin/ifconfig")
      return Promise.resolve(this.#ifconfig(args));

    return Promise.resolve(
      args.includes("get") && !this.ipv6Route
        ? "route: writing to routing socket: not in table"
        : "",
    );
  };

  #ifconfig([, , address, ...change]: readonly string[]): string {
    if (address === undefined)
      return [...this.loopback]
        .map((owned) => `\tinet6 ${owned} prefixlen 128 \n`)
        .join("");
    if (change.includes("-alias")) this.loopback.delete(address);
    else this.loopback.add(address);

    return "";
  }
}

export function passingSummary(): RunSummary {
  return {
    ...emptySummary({ previous: "0.1.0", current: "0.320.1" }),
    scenarios: EXPECTED.scenarios.map((id) => ({
      id,
      status: "passed",
      duration_ms: 1,
      assertions: [{ id: "holds", ok: true }],
    })),
    offline: {
      verified: true,
      verified_accounts: EXPECTED.accounts,
      unexpected_blocked_packets: 0,
    },
  };
}

export const commandExit = (
  status: number,
  stdout = "",
  stderr = "",
): Execution => ({
  status,
  stdout,
  stderr,
});

/** Answers the commands that end a host's services and processes, from memory. */
export class FakeServices {
  readonly loaded = new Set<string>();
  /** Live processes per UID, and how many of them each `pkill` ends. */
  readonly processes = new Map<number, number>();
  endedPerKill = Infinity;
  /** Overrides the answer to each command line that contains the key. */
  readonly answers = new Map<string, Execution>();
  readonly commands: string[] = [];

  readonly clock: Clock = {
    now: () => this.#now,
    pause: (milliseconds) => {
      this.#now += milliseconds;

      return new Promise(setImmediate);
    },
  };

  #now = 0;

  readonly execute: Executor = (program, args) => {
    const command = [program, ...args].join(" ");
    this.commands.push(command);
    const answer = [...this.answers].find(([key]) => command.includes(key));

    return Promise.resolve(answer?.[1] ?? this.#answer(command));
  };

  #answer(command: string): Execution {
    if (command.includes("/launchctl ")) return this.#launchctl(command);
    if (command.includes("/pkill ")) return this.#kill(command);

    return commandExit(
      0,
      command.startsWith("/bin/ps ") ? this.#listing() : "",
    );
  }

  #launchctl(command: string): Execution {
    const [label = ""] = /com\.vulcancodehq\.foreman\.\w+$/.exec(command) ?? [];
    if (command.includes(" bootout ")) this.loaded.delete(label);
    else if (!this.loaded.has(label))
      return commandExit(
        113,
        "",
        `Bad request.\nCould not find service "${label}" in domain for system\n`,
      );

    return commandExit(0);
  }

  #kill(command: string): Execution {
    const uid = Number(command.split(" ").at(-1));
    const live = this.processes.get(uid) ?? 0;
    this.processes.set(uid, Math.max(0, live - this.endedPerKill));

    return commandExit(live > 0 ? 0 : 1);
  }

  #listing(): string {
    const lanes = [...this.processes].flatMap(([uid, live]) =>
      Array.from({ length: live }, () => `90001 ${String(uid)} ${String(uid)}`),
    );

    return [
      "1 0 0",
      "  431    -2    -2",
      `${String(process.pid)} 501 501`,
      ...lanes,
      "",
    ].join("\n");
  }
}

/** Refuses every signal to a child, as for a root-owned one, until the result is called. */
export function denySignals(t: TestContext): () => Promise<void> {
  const children = new Set<ChildProcess>();
  const denial = t.mock.method(
    ChildProcess.prototype,
    "kill",
    function (this: ChildProcess) {
      children.add(this);

      return !this.emit("error", new Error("kill EPERM"));
    },
  );

  const endChildren = async () => {
    denial.mock.restore();
    for (const child of children) {
      children.delete(child);
      const exited = once(child, "exit");
      child.ref();
      child.kill("SIGKILL");
      await exited;
    }
  };

  t.after(endChildren);

  return endChildren;
}

/** How long the suite polls a live service by default. */
export const POLLING_MS = 45_000;

export const isPublicFailure = (error: unknown) =>
  error instanceof PublicFailure && !(error instanceof CommandFailure);

/** A synthetic lane capability in the real wire format. */
export const CAPABILITY = `v1.${"c1aims".repeat(8)}.${"s1gned".repeat(8)}`;

interface LaneRequest {
  socket: string;
  op: string;
  params: Fields;
}

const LANE_SOCKETS = new Set(
  Object.keys(PEER_CASES).map((name) => name.split(" ")[0] ?? ""),
);

/** Serves every socket that the probes call. `answer` returns "ok" or `code: message`. */
async function fakeDaemons(
  t: TestContext,
  answer: (request: LaneRequest) => string,
) {
  const runDir = temporaryDirectory(t);
  const requests: LaneRequest[] = [];
  for (const name of LANE_SOCKETS) {
    const server = createServer((socket) => {
      socket.once("data", (frame: Buffer) => {
        const text = frame.subarray(4).toString();
        const { id, op, params } = jsonRecord(JSON.parse(text));
        const fields = jsonRecord(params);
        const request = { socket: name, op: String(op), params: fields };
        requests.push(request);
        const [code, message] = answer(request).split(": ");
        const body = Buffer.from(
          JSON.stringify({
            v: 1,
            id,
            ok: code === "ok",
            error: { code, message },
          }),
        );
        const header = Buffer.alloc(4);
        header.writeUInt32BE(body.length);
        socket.end(Buffer.concat([header, body]));
      });
    });
    const path = join(runDir, name);
    mkdirSync(dirname(path), { recursive: true });
    server.listen(path);
    await once(server, "listening");

    t.after(() => server.close());
  }

  return { runDir, requests };
}

const PROBES = resolve(
  import.meta.dirname,
  "../../scripts/macos-e2e/drivers/isolation-probes.ts",
);

/** Runs one mode of the isolation probes against fake daemons, with `CAPABILITY` on its stdin. */
export async function runProbe(
  t: TestContext,
  args: readonly string[],
  answer: (request: LaneRequest) => string,
) {
  const { runDir, requests } = await fakeDaemons(t, answer);
  const { stdout } = await run(process.execPath, [PROBES, ...args], {
    input: CAPABILITY,
    env: { PATH: process.env.PATH, FOREMAN_E2E_RUN_DIR: runDir },
  });

  return { stdout, requests, report: jsonRecord(JSON.parse(stdout)) };
}
