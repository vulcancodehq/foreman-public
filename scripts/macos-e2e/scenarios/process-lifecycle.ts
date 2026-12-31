import { cpSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import {
  matching,
  positiveInteger,
  rows,
  text,
  type Fields,
} from "../../packaging/json-fields.ts";
import { LANE_CASES, LIVE_CASES } from "../drivers/isolation-probes.ts";
import { SEEDS } from "../lib/configure.ts";
import { pathExists } from "../lib/absence.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import {
  founderRpc,
  foremanJson,
  status,
  waitForForemand,
} from "../lib/foreman.ts";
import type { Host } from "../lib/host.ts";
import {
  ROOT_FILE,
  ROOT_PROGRAM,
  installDirectory,
  installText,
} from "../lib/install.ts";
import {
  DIAGNOSTIC_SOURCE,
  DIAG_STATE,
  RUN_DIR,
  SHARED,
} from "../lib/layout.ts";
import { checkProbes } from "../lib/probes.ts";
import {
  asUser,
  isGone,
  processGroup,
  run,
  sudo,
  until,
} from "../lib/process.ts";
import { ensureFullHost } from "../lib/provision.ts";
import {
  laneRecord,
  launchLane,
  readMarker,
  reclaimLane,
  registerRepository,
  requestExit,
  runProbes,
  stopLane,
  takeCapability,
  withLane,
  type Lane,
} from "../lib/repository.ts";
import { crashForemand, foremandLeaks } from "../lib/services.ts";
import type { Check } from "../lib/summary.ts";
import { checkBasePruning } from "./loopback-refine-bridge-prune.ts";

const stat = async (format: string, ...paths: string[]) =>
  (await sudo(["/usr/bin/stat", "-f", format, ...paths])).stdout.trim();

async function groupsOf(pids: readonly number[]): Promise<number[]> {
  const groups: number[] = [];
  for (const pid of pids) groups.push(await processGroup(pid));

  return [...new Set(groups)];
}

/** Waits for ESRCH, which a zombie or a process of another account does not give. */
const allGone = (pids: readonly number[], groups: readonly number[]) =>
  until("every lane process and group to be gone", () =>
    Promise.resolve(
      [...pids, ...groups.map((group) => -group)].every((id) => isGone(id)),
    ),
  ).catch(() => false);

async function buildLeases(lane: Lane): Promise<Fields[]> {
  const governor = jsonRecord((await status()).governor);

  return rows(jsonRecord(governor.build_slots), "leases").filter(
    ({ holder_id }) => holder_id === lane.attemptId,
  );
}

async function checkReclaimed(
  check: Check,
  phase: string,
  lane: Lane,
): Promise<void> {
  const reclaimed = await reclaimLane(lane);
  const absent = await until(
    "the workspace to disappear",
    async () => !(await pathExists(lane.workspace)),
  ).catch(() => false);
  check(
    `${phase}: retire and verify reclaim the writable workspace`,
    reclaimed?.workspace_reclaimed === true && absent,
    reclaimed,
  );
}

/** Checks what the checkout shows. It cannot tell an APFS clone from a recursive copy. */
async function checkCheckout(
  host: Host,
  check: Check,
  lane: Lane,
): Promise<void> {
  const { headSha } = host.artifacts;
  const base = join(SHARED, "git/bases", FIXTURE_REPO, headSha);
  const mirror = join(SHARED, "git/mirrors", `${FIXTURE_REPO}.git`);
  const device = await run("/bin/df", ["-P", base]);
  const mounts = await run("/sbin/mount", ["-t", "apfs"]);
  const volume = device.stdout.trim().split("\n").at(-1)?.split(/\s+/)[0] ?? "";
  const record = `${base}.git.digest`;
  const listing = await run("/bin/ls", ["-A", join(base, "..")]);
  const siblings = listing.stdout.split("\n").filter(Boolean).sort();
  const published = [headSha, `${headSha}.git`, `${headSha}.git.digest`];
  check(
    "checkout: the published base tree and Git snapshot are read-only on an APFS volume",
    siblings.join() === published.join() &&
      (await stat("%Su %Lp", base, `${base}.git`)) ===
        `${host.founder} 555\n${host.founder} 555` &&
      (await stat("%Su %HT %z", record)) ===
        `${host.founder} Regular File 64` &&
      volume.startsWith("/dev/") &&
      mounts.stdout.includes(`${volume} on `),
    { siblings, volume },
  );

  const git = async (...args: string[]) => {
    const command = ["/usr/bin/git", "-C", lane.workspace, ...args];

    return (await asUser(lane.user, command)).stdout.trim();
  };

  const head = await git("rev-parse", "HEAD");
  const changes = await git("status", "--porcelain", "--untracked-files=no");
  const owners = [await stat("%Su", mirror), await stat("%Su", lane.workspace)];
  check(
    "checkout: the lane fetched the commit from the founder-owned mirror",
    head === headSha &&
      changes === "" &&
      owners[0] === host.founder &&
      owners[1] === lane.user,
    { head, changes, owners },
  );
}

async function buildAndStop(host: Host, check: Check): Promise<void> {
  const lane = await launchLane(host, 21, {
    account: "primary",
    script: "build",
  });
  await withLane(lane, async () => {
    await checkCheckout(host, check, lane);
    const build = await readMarker(lane, "build");
    const child = positiveInteger(build, "pid");
    const leases = await buildLeases(lane);
    check(
      "build: foreman exec holds one governor lease for the lane",
      leases.length === 1 && leases[0]?.lease_id === build.lease,
      leases,
    );
    const marker = await readMarker(lane, "session");
    const { session } = marker;
    const captured = await until(
      "foremand to read the lane's output",
      async () => {
        const { thread_id } = await laneRecord(lane);

        return typeof thread_id === "string" && thread_id;
      },
    ).catch(() => null);
    check(
      "build: foreman lanes reports the session that the lane printed",
      typeof session === "string" && captured === session,
      { session, captured },
    );
    const pids = [lane.pid, positiveInteger(marker, "pid"), child];
    const groups = await groupsOf(pids);
    const stopped = await stopLane(lane);
    check(
      "stop: the lane exits and loses its capability",
      stopped.new_state === "exited" && stopped.capability_revoked === true,
      stopped,
    );
    check(
      "stop: the lane, its build and their process groups give ESRCH",
      await allGone(pids, groups),
      { pids, groups },
    );
    const after = await buildLeases(lane);
    check("stop: the build lease is released", after.length === 0, after);
    await checkReclaimed(check, "stop", lane);
  });
}

interface TrackedLane {
  lane: Lane;
  pids: number[];
  groups: number[];
}

async function withTrackedLane(
  host: Host,
  { issue, script }: { issue: number; script: "hold" | "exit" },
  work: (tracked: TrackedLane) => Promise<void>,
): Promise<void> {
  const lane = await launchLane(host, issue, { account: "primary", script });
  await withLane(lane, async () => {
    const marker = await readMarker(lane, "session");
    const pids = [lane.pid, positiveInteger(marker, "pid")];
    await work({ lane, pids, groups: await groupsOf(pids) });
  });
}

async function killForemand(check: Check, phase: string): Promise<void> {
  await crashForemand();
  await waitForForemand(false);
  const leaks = await foremandLeaks();
  check(
    `${phase}: the automatic successor inherits no listed credential or proxy`,
    leaks.length === 0,
    leaks,
  );
}

async function checkReattached(
  check: Check,
  phase: string,
  { lane, pids }: TrackedLane,
): Promise<void> {
  const record = await laneRecord(lane);
  check(
    `${phase}: foremand reattaches to the same live process`,
    record.state === "running" &&
      record.pid === lane.pid &&
      pids.every((pid) => !isGone(pid)),
    record,
  );
}

async function checkIndependentExit(
  check: Check,
  { lane, pids, groups }: TrackedLane,
): Promise<void> {
  await requestExit(lane);
  const exited = await until(
    "foremand to notice the exit",
    async () => (await laneRecord(lane)).state === "exited",
  ).catch(() => false);
  check(
    "recovered exit: foremand notices that the lane ended by itself",
    exited && (await allGone(pids, groups)),
    await laneRecord(lane),
  );
  await checkReclaimed(check, "recovered exit", lane);
}

/** Presents a capability that this suite kept to `foremand-lane.sock`, as the lane's account. */
async function checkCapability(
  check: Check,
  [phase, capability, state]: readonly [string, string, "live" | "revoked"],
): Promise<void> {
  checkProbes(check, phase, {
    reported: await runProbes("primary", ["lane", FIXTURE_REPO], {
      input: capability,
    }),
    cases: LANE_CASES[state],
  });
}

/** Later instances of `foremand` know only the stored hash of the capability that this returns. */
async function heldCapability(check: Check, lane: Lane): Promise<string> {
  checkProbes(check, "recovery: the capability before the crash", {
    reported: await readMarker(lane, "live"),
    cases: LIVE_CASES,
  });

  return takeCapability("primary");
}

async function checkRecoveredStop(
  check: Check,
  { lane, pids, groups }: TrackedLane,
  capability: string,
): Promise<void> {
  const stopped = await stopLane(lane);
  check(
    "recovered stop: foreman stop ends the reattached lane completely",
    stopped.new_state === "exited" && (await allGone(pids, groups)),
    stopped,
  );
  const revoked = [capability, "revoked"] as const;
  await checkCapability(check, ["recovered stop: the capability", ...revoked]);
  await killForemand(check, "revocation");
  await checkCapability(check, [
    "revocation: the capability after another crash",
    ...revoked,
  ]);
  await checkReclaimed(check, "recovered stop", lane);
}

async function killDaemonAndReattach(host: Host, check: Check): Promise<void> {
  await withTrackedLane(host, { issue: 22, script: "hold" }, async (held) => {
    const capability = await heldCapability(check, held.lane);
    const second = { issue: 23, script: "exit" } as const;
    await withTrackedLane(host, second, async (ending) => {
      await killForemand(check, "recovery");
      await checkReattached(check, "recovered stop", held);
      await checkCapability(check, [
        "recovery: the capability after the crash",
        capability,
        "live",
      ]);
      await checkReattached(check, "recovered exit", ending);
      await checkIndependentExit(check, ending);
    });
    await checkRecoveredStop(check, held, capability);
  });
}

const diagnose = (op: string, params: object) =>
  founderRpc(join(RUN_DIR, "diag/diag.sock"), op, {
    repo: FIXTURE_REPO,
    ...params,
  });

const DIAGNOSTIC_WORKSPACES = join(DIAG_STATE, "workspaces", FIXTURE_REPO);

async function diagnosticWorkspaces(): Promise<string[]> {
  const { stdout } = await sudo(["/bin/ls", "-A", DIAGNOSTIC_WORKSPACES]);

  return stdout.split("\n").filter(Boolean);
}

async function checkSeedCache(host: Host, check: Check): Promise<void> {
  const { headSha, repository } = host.artifacts;
  await installDirectory(DIAGNOSTIC_SOURCE, {
    owner: host.founder,
    group: host.group,
    mode: "0755",
  });
  const source = join(realpathSync(DIAGNOSTIC_SOURCE), "source");
  cpSync(repository, join(source, "mirrors", `${FIXTURE_REPO}.git`), {
    recursive: true,
  });
  const origin = { commit_sha: headSha, source_mirror_root: source };
  const imported = await diagnose("diag.sync_mirror", origin);
  check(
    "seed-cache: diagd imports the commit from the founder-owned mirror",
    imported.ok,
    imported,
  );

  const probe = (path: string) =>
    diagnose("diag.pr_check", {
      commit_sha: headSha,
      command: ["/bin/test", "-f", path],
    });

  const cold = await probe("package.json");
  const first = cold.ok ? jsonRecord(cold.result) : {};
  check(
    "seed-cache: a check without a seed runs in its own workspace",
    first.exit_code === 0 && first.seed_reused === false,
    cold,
  );
  const hash = matching(first, "dep_manifest_hash", /^[0-9a-f]{64}$/);
  const seeded = join(SEEDS, hash, "node_modules/synthetic");
  for (const path of [join(SEEDS, hash), join(seeded, ".."), seeded])
    await installDirectory(path, ROOT_PROGRAM);
  await installText("synthetic\n", join(seeded, "index.js"), ROOT_FILE);
  const warm = await probe("node_modules/synthetic/index.js");
  const second = warm.ok ? jsonRecord(warm.result) : {};
  check(
    "seed-cache: the next check clones the seed that its manifest names",
    second.exit_code === 0 && second.seed_reused === true,
    warm,
  );
  const reclaimed = await until(
    "diagd to reclaim its job workspaces",
    async () => (await diagnosticWorkspaces()).length === 0,
  ).catch(() => false);
  check("reaper: diagd reclaims both writable job workspaces", reclaimed);
}

async function checkReadOnlyReplay(host: Host, check: Check): Promise<void> {
  const replay = await diagnose("diag.replay", {
    commit_sha: host.artifacts.headSha,
    app_origin: "http://127.0.0.1:50000",
    scenario_id: "synthetic",
  });
  check(
    "issue-1990: the replay stops at the missing browser",
    !replay.ok && replay.code === "browser_error",
    replay,
  );
  const later = await diagnose("diag.pr_check", {
    commit_sha: host.artifacts.headSha,
    command: ["/bin/test", "-f", "package.json"],
  });
  const reclaimed = await until(
    "diagd to reclaim the replay and later job workspaces",
    async () => (await diagnosticWorkspaces()).length === 0,
  ).catch(() => false);
  check(
    "issue-1990: diagd reclaims the read-only replay workspace and a later job",
    later.ok && reclaimed,
    { later, left: await diagnosticWorkspaces() },
  );
}

export async function processLifecycle(
  host: Host,
  check: Check,
): Promise<void> {
  await ensureFullHost(host);
  await registerRepository(host);
  await buildAndStop(host, check);
  await killDaemonAndReattach(host, check);
  await checkSeedCache(host, check);
  await checkReadOnlyReplay(host, check);
  const source = join(realpathSync(DIAGNOSTIC_SOURCE), "source");
  await checkBasePruning(check, { ...host.artifacts, source, diagnose });
  const { lanes } = await foremanJson(["lanes", FIXTURE_REPO]);
  check(
    "lifecycle: no lane stays active",
    rows({ lanes }, "lanes").every(
      ({ state }) => text({ state }, "state") !== "running",
    ),
    lanes,
  );
}
