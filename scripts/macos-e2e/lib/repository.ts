import { createHmac, randomUUID } from "node:crypto";
import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import {
  positiveInteger,
  rows,
  text,
  type Fields,
} from "../../packaging/json-fields.ts";
import { USERS, type LaneAccount } from "./accounts.ts";
import { WEBHOOK_SECRET, configureBroker } from "./configure.ts";
import {
  CONTRACT_YAML,
  FIXTURE_REPO,
  ROUTED_ROUTE,
  readyIssueBody,
} from "./fixture.ts";
import { foremanJson, waitForForemand } from "./foreman.ts";
import { PublicFailure } from "./failure.ts";
import type { Host } from "./host.ts";
import { writePrivateFile } from "./install.ts";
import { WEBHOOK_PORT, founderPaths } from "./layout.ts";
import type { Artifacts } from "./prepared.ts";
import {
  abortable,
  asUser,
  until,
  type Clock,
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
    const [launched] = rows(await foremanJson(command, options), "launched");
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

export function readMarker(lane: Lane, name: string): Promise<Fields> {
  return until(`lane #${String(lane.issue)} to write ${name}`, async () => {
    const { code, stdout } = await asUser(
      lane.user,
      ["/bin/cat", `${lane.workspace}/.foreman-e2e-${name}.json`],
      { allowFailure: true },
    );

    return code === 0 && jsonRecord(JSON.parse(stdout));
  });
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

/** Closes the lane's issue once `work` has ended the lane. If `work` fails, also stops the lane. */
export async function withLane<T>(
  { issue }: Pick<Lane, "issue">,
  work: () => Promise<T>,
  options?: LaneOptions,
): Promise<T> {
  let result: T;
  try {
    result = await work();
  } catch (error) {
    await abandonLane(issue, options);
    throw error;
  }
  await closeIssue(issue, options);

  return result;
}
