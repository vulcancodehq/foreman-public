import { join } from "node:path";
import {
  CAPABILITY_CASES,
  FENCE_CASES,
  FILE_CASES,
  FOREIGN_CASES,
  LIVE_CASES,
  PEER_CASES,
  REVOKED_CASES,
  SEATBELT_READS,
  TCC_FOLDER,
} from "../drivers/isolation-probes.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import { USERS, homeOf, type LaneAccount } from "../lib/accounts.ts";
import { RESTORING, withRestored } from "../lib/configure.ts";
import { recordDiagnostic } from "../lib/failure.ts";
import { FIXTURE_REPO } from "../lib/fixture.ts";
import { founderRpc } from "../lib/foreman.ts";
import { verifyEgressBlocked, type Host } from "../lib/host.ts";
import {
  installPrivateDirectory,
  installText,
  privateTo,
  writePrivateFile,
} from "../lib/install.ts";
import {
  BROKER_DIR,
  FOREMAND,
  LOG_DIR,
  REVIEWER_CONFIG,
  RUN_DIR,
  SHARED,
  TRANSCRIPTS,
  founderPaths,
} from "../lib/layout.ts";
import { checkProbes } from "../lib/probes.ts";
import { asUser, runJson, sudo } from "../lib/process.ts";
import { ensureFullHost } from "../lib/provision.ts";
import {
  launchLane,
  probeRevoked,
  readMarker,
  reclaimLane,
  registerRepository,
  runProbes,
  stopLane,
  takeCapability,
  withLane,
} from "../lib/repository.ts";
import {
  CREDENTIAL_CASES,
  judgesCredential,
  laneExecArgs,
} from "../lib/routes.ts";
import { launchdState } from "../lib/services.ts";
import type { Check } from "../lib/summary.ts";

const LANES = [
  { account: "primary", sibling: "routed", issue: 11 },
  { account: "routed", sibling: "primary", issue: 12 },
] as const;

const siblingFile = (account: LaneAccount) =>
  join(SHARED, "workspaces", account, ".foreman-e2e-canary");

/** No daemon lists or removes a file of this name, because it holds no UUID. */
const RECORD = "foreman-e2e-canary.jsonl";

const laneLog = () => join(founderPaths().laneLogs, RECORD);

const protectedFiles = (
  sibling: LaneAccount,
): Record<keyof typeof FILE_CASES, string> => ({
  "broker-pem": join(BROKER_DIR, "control.pem"),
  "broker-config": join(BROKER_DIR, "brokerd.json"),
  "broker-log": join(LOG_DIR, "brokerd/brokerd.log"),
  "reviewer-config": REVIEWER_CONFIG,
  "founder-home": founderPaths().canary,
  "lane-log": laneLog(),
  "reviewer-transcript": join(TRANSCRIPTS.reviewer, RECORD),
  "qa-transcript": join(TRANSCRIPTS.qa, RECORD),
  "sibling-workspace": siblingFile(sibling),
});

/** Creates each record that a lane must not read, because a missing one would prove nothing. */
async function seedRecords(): Promise<void> {
  const { canary } = founderPaths();
  await writePrivateFile(canary, "synthetic founder canary\n");
  await writePrivateFile(laneLog(), "synthetic lane log\n");
  for (const service of ["reviewer", "qa"] as const) {
    const [user, directory] = [USERS[service], TRANSCRIPTS[service]];
    await asUser(user, ["/bin/mkdir", "-p", "-m", "0700", directory]);
    const file = join(directory, RECORD);
    await installText("synthetic transcript\n", file, privateTo(user));
  }
  for (const { account } of LANES)
    await asUser(USERS[account], ["/usr/bin/touch", siblingFile(account)]);
}

/** The QA history answers only on `qa-founder.sock`, whoever asks on the socket of the lanes. */
async function checkFounderChannels(check: Check): Promise<void> {
  const ask = (socket: string, op: string) =>
    founderRpc(join(RUN_DIR, socket), op, {});

  for (const [socket, op] of [
    ["qa/qa-founder.sock", "qa.list_assessments"],
    ["reviewer/reviewer.sock", "reviewer.list_jobs"],
  ] as const) {
    const listed = await ask(socket, op);
    check(`founder: ${socket} answers ${op}`, listed.ok, listed);
  }
  for (const op of [
    "qa.list_assessments",
    "qa.assessment_detail",
    "qa.transcript",
  ]) {
    const refused = await ask("qa/qa-lane.sock", op);
    check(
      `founder: qa/qa-lane.sock refuses ${op}`,
      !refused.ok && refused.code === "forbidden",
      refused,
    );
  }
}

/** Whether launchd starts a job outside the founder's audit session, whose TCC grants it would hold. */
export const createsSession = ({ SessionCreate }: Fields) =>
  SessionCreate === true;

async function checkSession(check: Check): Promise<void> {
  const args = ["-convert", "json", "-o", "-", "--", founderPaths().agent];
  const agent = await runJson("/usr/bin/plutil", args);
  const state = await launchdState("foremand");
  check(
    "foremand: the installed launch agent creates its own session",
    createsSession(agent),
    { SessionCreate: agent.SessionCreate, state },
  );
  const created = state?.includes("creates session");
  recordDiagnostic("launchd reports a created session", created);
}

/** Proves that only Seatbelt can refuse these paths to a lane, because its account can open them. */
async function checkReadable(check: Check, account: LaneAccount) {
  const user = USERS[account];
  const folder = join(homeOf(user), TCC_FOLDER);
  await asUser(user, ["/bin/mkdir", "-p", "-m", "0700", folder]);
  const paths = { "tcc-folder": folder, volumes: "/Volumes" };
  checkProbes(check, `${user} outside Seatbelt`, {
    reported: await runProbes(account, ["files", JSON.stringify(paths)]),
    cases: SEATBELT_READS,
  });
}

/** Starts a program through `lane-exec` with credential files in a home that no lane uses. */
async function checkCredentials(check: Check): Promise<void> {
  const user = USERS.routed;
  const scratch = "foreman-e2e-credentials";
  const directory = `${scratch}/.config/foreman-lanes`;
  const home = join(homeOf(user), scratch);
  const target = join(homeOf(user), directory, "model-env.json");
  await withRestored(async () => {
    await installPrivateDirectory(user, homeOf(user), directory);
    for (const entry of CREDENTIAL_CASES) {
      const { name, file, mode = "0600" } = entry;
      await installText(`{${file}}`, target, { ...privateTo(user), mode });
      const args = [FOREMAND, ...laneExecArgs(home)];
      const result = await asUser(user, args, { allowFailure: true });
      check(
        `${user}: lane-exec judges ${name}`,
        judgesCredential(entry, result),
        result,
      );
    }
  }, [() => asUser(user, ["/bin/rm", "-rf", "--", home], RESTORING)]);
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
    reported: await runProbes(account, [
      "boundaries",
      JSON.stringify(files),
      FIXTURE_REPO,
    ]),
    cases: { ...FILE_CASES, ...PEER_CASES, ...CAPABILITY_CASES },
  });
}

async function checkLiveLane(
  host: Host,
  check: Check,
  { account, sibling, issue }: (typeof LANES)[number],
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
    const capability = await takeCapability(account);
    checkProbes(check, `${USERS[sibling]} with the capability of ${user}`, {
      reported: await runProbes(sibling, ["foreign", FIXTURE_REPO], {
        input: capability,
      }),
      cases: FOREIGN_CASES,
    });
    const stopped = await stopLane(lane);
    check(
      `${user}: foreman stop revokes the capability`,
      stopped.new_state === "exited" && stopped.capability_revoked === true,
      stopped,
    );
    checkProbes(check, `${user} after stop`, {
      reported: await probeRevoked(account, capability),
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
  await seedRecords();
  await checkFounderChannels(check);
  await checkSession(check);
  await checkCredentials(check);
  for (const lane of LANES) {
    const user = USERS[lane.account];
    await checkBoundaries(check, lane);
    await verifyEgressBlocked(host, user);
    check(
      `${user}: PF blocks each egress probe and counts it on its rule`,
      host.fence.verifiedAccounts.includes(user),
    );
    await checkReadable(check, lane.account);
    await checkLiveLane(host, check, lane);
  }
}
