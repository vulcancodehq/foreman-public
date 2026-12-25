import { createHmac, randomUUID } from "node:crypto";
import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import {
  positiveInteger,
  rows,
  text,
  type Fields,
} from "../../packaging/json-fields.ts";
import { LANE_CODES, LANE_ENDS } from "../drivers/implement-lane.ts";
import { REVOKED_CASES } from "../drivers/isolation-probes.ts";
import { USERS, type LaneAccount } from "./accounts.ts";
import { WEBHOOK_SECRET, configureBroker } from "./configure.ts";
import {
  CONTRACT_YAML,
  FIXTURE_REPO,
  ROUTED_ROUTE,
  readyIssueBody,
} from "./fixture.ts";
import { foremanJson, outlastPressure, waitForForemand } from "./foreman.ts";
import { PublicFailure, recordDiagnostic } from "./failure.ts";
import type { Host } from "./host.ts";
import { writePrivateFile } from "./install.ts";
import { DRIVERS, NODE, WEBHOOK_PORT, founderPaths } from "./layout.ts";
import type { Artifacts } from "./prepared.ts";
import {
  abortable,
  asUser,
  until,
  type Clock,
  type CommandOptions,
  type Executor,
} from "./process.ts";
import { restartForemand, restartSidecars } from "./services.ts";

export interface Lane {
  issue: number;
  account: LaneAccount;
  user: string;
  attemptId: string;
  pid: number;
  workspace: string;
}

/**
 * Registers the local bare repository. foremand would sync a registered repository with GitHub,
 * so the broker first loses its control-plane App and foremand restarts without a sync client.
 */
export async function registerRepository(host: Host): Promise<void> {
  if (host.repositoryRegistered) return;
  await configureBroker(host.mode ?? "full", host.founder, {
    controlPlane: false,
  });
  await restartSidecars(["brokerd"], false);
  await restartForemand();
  await waitForForemand(false);
  const { headSha, repository } = host.artifacts;
  await registerCheckout({
    checkout: repository,
    headSha,
    contract: CONTRACT_YAML,
  });
  host.repositoryRegistered = true;
}

export async function registerCheckout({
  checkout,
  headSha,
  contract,
}: {
  checkout: string;
  headSha: string;
  contract: string;
}): Promise<void> {
  const config = join(founderPaths().home, "foreman.yml");
  await writePrivateFile(config, contract);
  await foremanJson([
    "register",
    FIXTURE_REPO,
    "--checkout-path",
    checkout,
    "--default-branch",
    "main",
    "--default-sha",
    headSha,
    "--config",
    config,
    "--config-sha",
    headSha,
  ]);
}

interface LaneOptions {
  /** Replaces the installed CLI in tests. */
  execute?: Executor;
  clock?: Clock;
}

const lastUpdates = new Map<number, number>();

/**
 * foremand orders the versions of an issue by whole seconds. If two different versions share one,
 * it reads the issue from GitHub, which the stock suite cannot reach.
 */
function nextUpdate(issue: number): string {
  const now = Math.floor(Date.now() / 1_000);
  const seconds = Math.max(now, (lastUpdates.get(issue) ?? 0) + 1);
  lastUpdates.set(issue, seconds);

  return new Date(seconds * 1_000).toISOString().replace(".000Z", "Z");
}

async function sendIssueEvent(
  action: "opened" | "closed",
  issue: Fields,
): Promise<void> {
  const payload = JSON.stringify({
    action,
    repository: { full_name: FIXTURE_REPO },
    issue,
  });
  const digest = createHmac("sha256", WEBHOOK_SECRET)
    .update(payload)
    .digest("hex");
  const response = await abortable((interrupted) =>
    fetch(`http://127.0.0.1:${String(WEBHOOK_PORT)}/foreman/webhooks`, {
      method: "POST",
      redirect: "error",
      signal: AbortSignal.any([interrupted, AbortSignal.timeout(15_000)]),
      body: payload,
      headers: {
        "content-type": "application/json",
        "x-github-event": "issues",
        "x-github-delivery": randomUUID(),
        "x-hub-signature-256": `sha256=${digest}`,
      },
    }),
  );
  if (!response.ok)
    throw new PublicFailure(
      `foremand refused the webhook with ${String(response.status)}`,
    );
}

const readyIssues = async (options?: LaneOptions) =>
  rows(await foremanJson(["plan", FIXTURE_REPO], options), "ready");

async function seedIssue(
  headSha: string,
  number: number,
  options?: LaneOptions,
): Promise<void> {
  const updatedAt = nextUpdate(number);
  await sendIssueEvent("opened", {
    number,
    state: "open",
    title: `Synthetic issue ${String(number)}`,
    body: readyIssueBody(headSha, updatedAt),
    labels: ["area: fixture", "priority: p2", "spec: ready"].map((name) => ({
      name,
    })),
    milestone: { title: "v1" },
    type: { name: "Task" },
    updated_at: updatedAt,
  });
  await until(
    `issue #${String(number)} to be ready`,
    async () =>
      (await readyIssues(options)).some(
        (issue) => issue.number === number && issue.admitted === true,
      ),
    options,
  );
}

async function closeIssue(
  number: number,
  options?: LaneOptions,
): Promise<void> {
  await sendIssueEvent("closed", {
    number,
    state: "closed",
    updated_at: nextUpdate(number),
  });
  await until(
    `issue #${String(number)} to leave the plan`,
    async () =>
      (await readyIssues(options)).every((issue) => issue.number !== number),
    options,
  );
}

async function abandonLane(
  issue: number,
  options?: LaneOptions,
): Promise<void> {
  await stopLane({ issue }, options).catch(() => null);
  await closeIssue(issue, options).catch(() => null);
}

export const capabilityFile = (account: LaneAccount) =>
  `/Users/Shared/foreman/caches/${account}/foreman-e2e-capability`;

const CAPABILITY_RE = /^v1\.[\w-]{20,}\.[\w-]{32,}$/;

/** Runs `work`, then `cleanUp`, whose own failure never hides that of `work`. */
export async function withCleanup<T>(
  work: () => Promise<T>,
  cleanUp: () => Promise<unknown>,
): Promise<T> {
  let result: T;
  try {
    result = await work();
  } catch (error) {
    await cleanUp().catch(() => null);
    throw error;
  }
  await cleanUp();

  return result;
}

/** Removes the capability that a lane of the account recorded, if no probe has taken it. */
export const discardCapability = (
  account: LaneAccount,
  options?: LaneOptions,
) =>
  asUser(USERS[account], ["/bin/rm", "-f", "--", capabilityFile(account)], {
    ...options,
    uninterruptible: true,
  });

async function readCapability(
  account: LaneAccount,
  options?: LaneOptions,
): Promise<string> {
  const file = ["/bin/cat", capabilityFile(account)];
  const { stdout } = await asUser(USERS[account], file, options);
  if (!CAPABILITY_RE.test(stdout))
    throw new PublicFailure("The lane recorded no capability");

  return stdout;
}

/**
 * Reads the capability that the account's newest lane recorded, and removes its file. Pass it on
 * only through the stdin of `runProbes`, so that no other account finds it in a file or an argument.
 */
export const takeCapability = (
  account: LaneAccount,
  options?: LaneOptions,
): Promise<string> =>
  withCleanup(
    () => readCapability(account, options),
    () => discardCapability(account, options),
  );

/** Runs one mode of the isolation probes as a lane account, with a capability as its `input`. */
export async function runProbes(
  account: LaneAccount,
  args: readonly string[],
  options?: CommandOptions,
): Promise<Fields> {
  const { stdout } = await asUser(
    USERS[account],
    [NODE, `${DRIVERS}/isolation-probes.ts`, ...args],
    { timeoutMs: 70_000, ...options },
  );

  return jsonRecord(JSON.parse(stdout));
}

/** Uses a capability once on every lane socket, which `foreman stop` revokes before it replies. */
export const probeRevoked = (
  account: LaneAccount,
  capability: string,
  options?: CommandOptions,
): Promise<Fields> =>
  runProbes(account, ["revoked", FIXTURE_REPO], {
    ...options,
    input: capability,
  });

const isRevoked = (reported: Fields) =>
  Object.entries(REVOKED_CASES).every(([name, codes]) =>
    codes.some((code) => code === reported[name]),
  );

/**
 * Polls every lane socket until each one refuses a capability that `foremand` revokes by itself,
 * because it announces a parked or ended lane first. Returns the last report, also when time is up.
 */
export async function settledRevocation(
  account: LaneAccount,
  capability: string,
  options?: LaneOptions,
): Promise<Fields> {
  const reports: Fields[] = [];
  try {
    return await until(
      "every lane socket to refuse a revoked capability",
      async (timeoutMs) => {
        const attempt = { ...options, timeoutMs };
        const report = await probeRevoked(account, capability, attempt);
        reports.push(report);

        return isRevoked(report) && report;
      },
      options,
    );
  } catch (error) {
    const last = reports.at(-1);
    if (last === undefined) throw error;

    return last;
  }
}

interface LaneRequest extends LaneOptions {
  account: LaneAccount;
  script: string;
}

/** Seeds an issue and launches its lane, which the caller hands to `withLane` at once. */
export async function launchLane(
  { artifacts: { headSha } }: { artifacts: Pick<Artifacts, "headSha"> },
  issue: number,
  { account, script, ...options }: LaneRequest,
): Promise<Lane> {
  const command = [
    "launch",
    FIXTURE_REPO,
    String(issue),
    "--account",
    account,
    "--route",
    account === "routed" ? ROUTED_ROUTE : "claude",
    "--env",
    `FOREMAN_E2E_LANE=${script}`,
    "--env",
    `FOREMAN_E2E_REPO=${FIXTURE_REPO}`,
    "--env",
    `FOREMAN_E2E_CAPABILITY_FILE=${capabilityFile(account)}`,
  ];
  try {
    await seedIssue(headSha, issue, options);
    const report = await outlastPressure(
      `lane #${String(issue)}`,
      () => foremanJson(command, options),
      options,
    );
    const [launched] = rows(report, "launched");
    if (!launched) throw new PublicFailure("foreman launch started no lane");

    return {
      issue,
      account,
      user: USERS[account],
      attemptId: text(launched, "attempt_id"),
      pid: positiveInteger(launched, "pid"),
      workspace: text(launched, "workspace_path"),
    };
  } catch (error) {
    await abandonLane(issue, options);
    await discardCapability(account, options).catch(() => null);
    throw error;
  }
}

export async function laneRecord(lane: Lane): Promise<Fields> {
  const { lanes } = await foremanJson(["lanes", FIXTURE_REPO, "--all"]);
  const record = rows({ lanes }, "lanes").find(
    ({ attempt_id }) => attempt_id === lane.attemptId,
  );
  if (!record)
    throw new PublicFailure(`Foreman lost lane #${String(lane.issue)}`);

  return record;
}

const isLaneStatus = (status: unknown) =>
  LANE_ENDS.some((end) => end === status) ||
  (Number.isInteger(status) && Number(status) >= 0 && Number(status) <= 255);

/** Names a lane's failure by its known code and status. Only the diagnostics keep the marker. */
export function endedTooEarly(
  issue: number,
  marker: Fields | null,
): PublicFailure {
  const subject = `Lane #${String(issue)} ended too early`;
  recordDiagnostic(subject, marker);
  if (marker === null) return new PublicFailure(`${subject} (unrecorded)`);
  const { code, status } = marker;
  const known = LANE_CODES.find((entry) => entry === code) ?? "unknown";
  const suffix = isLaneStatus(status) ? `:${String(status)}` : "";

  return new PublicFailure(`${subject} (${known}${suffix})`);
}

export async function readMarker(
  lane: Pick<Lane, "issue" | "user" | "workspace">,
  name: string,
  options?: LaneOptions,
): Promise<Fields> {
  const read = async (marker: string) => {
    const { code, stdout } = await asUser(
      lane.user,
      ["/bin/cat", `${lane.workspace}/.foreman-e2e-${marker}.json`],
      { ...options, allowFailure: true },
    );

    return code === 0 && jsonRecord(JSON.parse(stdout));
  };

  try {
    return await until(
      `lane #${String(lane.issue)} to write ${name}`,
      () => read(name),
      options,
    );
  } catch (error) {
    const failed = await read("error").catch(() => false as const);
    throw failed === false ? error : endedTooEarly(lane.issue, failed);
  }
}

export const requestExit = ({ user, workspace }: Lane) =>
  asUser(user, ["/usr/bin/touch", `${workspace}/.foreman-e2e-exit`]);

export const stopLane = (
  { issue }: Pick<Lane, "issue">,
  options?: LaneOptions,
) => foremanJson(["stop", FIXTURE_REPO, String(issue)], options);

export async function reclaimLane(lane: Lane): Promise<Fields | undefined> {
  await foremanJson(["retire", FIXTURE_REPO, String(lane.issue), "--founder"]);
  const report = await foremanJson(["verify", FIXTURE_REPO]);

  return rows(report, "verified").find(
    ({ attempt_id }) => attempt_id === lane.attemptId,
  );
}

/**
 * Closes the lane's issue once `work` has ended the lane. If `work` fails, also stops the lane.
 * Either way, no file keeps the lane's capability.
 */
export const withLane = <T>(
  { issue, account }: Pick<Lane, "issue" | "account">,
  work: () => Promise<T>,
  options?: LaneOptions,
): Promise<T> =>
  withCleanup(
    async () => {
      let result: T;
      try {
        result = await work();
      } catch (error) {
        await abandonLane(issue, options);
        throw error;
      }
      await closeIssue(issue, options);

      return result;
    },
    () => discardCapability(account, options),
  );
