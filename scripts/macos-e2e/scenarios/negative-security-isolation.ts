import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import {
  FENCE_CASES,
  FILE_CASES,
  LIVE_CASES,
  PEER_CASES,
  REVOKED_CASES,
} from "../drivers/isolation-probes.ts";
import { USERS, type LaneAccount } from "../lib/accounts.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { verifyEgressBlocked, type Host } from "../lib/host.ts";
import { writePrivateFile } from "../lib/install.ts";
import {
  BROKER_DIR,
  DRIVERS,
  LOG_DIR,
  NODE,
  REVIEWER_CONFIG,
  SHARED,
  founderPaths,
} from "../lib/layout.ts";
import { checkProbes } from "../lib/probes.ts";
import { asUser, sudo } from "../lib/process.ts";
import { ensureFullHost } from "../lib/provision.ts";
import {
  capabilityFile,
  launchLane,
  readMarker,
  reclaimLane,
  registerRepository,
  stopLane,
  withLane,
} from "../lib/repository.ts";
import type { Check } from "../lib/summary.ts";

const LANES = [
  { account: "primary", sibling: "routed", issue: 11 },
  { account: "routed", sibling: "primary", issue: 12 },
] as const;

const siblingFile = (account: LaneAccount) =>
  join(SHARED, "workspaces", account, ".foreman-e2e-canary");

const protectedFiles = (
  sibling: LaneAccount,
): Record<keyof typeof FILE_CASES, string> => ({
  "broker-pem": join(BROKER_DIR, "control.pem"),
  "broker-config": join(BROKER_DIR, "brokerd.json"),
  "broker-log": join(LOG_DIR, "brokerd/brokerd.log"),
  "reviewer-config": REVIEWER_CONFIG,
  "founder-home": founderPaths().canary,
  "sibling-workspace": siblingFile(sibling),
});

async function runProbes(user: string, args: readonly string[]) {
  const { stdout } = await asUser(
    user,
    [NODE, `${DRIVERS}/isolation-probes.ts`, ...args],
    { timeoutMs: 70_000 },
  );

  return jsonRecord(JSON.parse(stdout));
}

async function checkBoundaries(
  check: Check,
  { account, sibling }: (typeof LANES)[number],
): Promise<void> {
  const user = USERS[account];
  const files = protectedFiles(sibling);
  for (const path of Object.values(files))
    await sudo(["/bin/test", "-f", path]);
  checkProbes(check, `${user} boundaries`, {
    reported: await runProbes(user, ["boundaries", JSON.stringify(files)]),
    cases: { ...FILE_CASES, ...PEER_CASES },
  });
}

async function checkLiveLane(
  host: Host,
  check: Check,
  { account, issue }: (typeof LANES)[number],
): Promise<void> {
  const user = USERS[account];
  const lane = await launchLane(host, issue, { account, script: "isolation" });
  await withLane(lane, async () => {
    check(
      `${user}: the lane runs in its own account's workspace root`,
      lane.workspace.startsWith(`${join(SHARED, "workspaces", account)}/`),
      lane.workspace,
    );
    checkProbes(check, `${user} live lane`, {
      reported: await readMarker(lane, "isolation"),
      cases: { ...FENCE_CASES, ...LIVE_CASES },
    });
    const stopped = await stopLane(lane);
    check(
      `${user}: foreman stop revokes the capability`,
      stopped.new_state === "exited" && stopped.capability_revoked === true,
      stopped,
    );
    const file = capabilityFile(account);
    checkProbes(check, `${user} after stop`, {
      reported: await runProbes(user, ["revoked", FIXTURE_REPO, file]),
      cases: REVOKED_CASES,
    });
    const reclaimed = await reclaimLane(lane);
    check(
      `${user}: the workspace is reclaimed`,
      reclaimed?.workspace_reclaimed === true,
      reclaimed,
    );
  });
}

export async function negativeSecurityIsolation(
  host: Host,
  check: Check,
): Promise<void> {
  await ensureFullHost(host);
  await registerRepository(host);
  await writePrivateFile(founderPaths().canary, "synthetic founder canary\n");
  for (const { account } of LANES)
    await asUser(USERS[account], ["/usr/bin/touch", siblingFile(account)]);
  for (const lane of LANES) {
    const user = USERS[lane.account];
    await checkBoundaries(check, lane);
    await verifyEgressBlocked(host, user);
    check(
      `${user}: PF blocks each egress probe and counts it on its rule`,
      host.fence.verifiedAccounts.includes(user),
    );
    await checkLiveLane(host, check, lane);
  }
}
