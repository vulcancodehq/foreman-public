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
import { asUser, until } from "./process.ts";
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

async function seedIssue(host: Host, number: number): Promise<void> {
  const now = new Date().toISOString().replace(/\.\d+Z$/, "Z");
  const payload = JSON.stringify({
    action: "opened",
    repository: { full_name: FIXTURE_REPO },
    issue: {
      number,
      state: "open",
      title: `Synthetic issue ${String(number)}`,
      body: readyIssueBody(host.artifacts.headSha, now),
      labels: ["area: fixture", "priority: p2", "spec: ready"].map((name) => ({
        name,
      })),
      milestone: { title: "v1" },
      type: { name: "Task" },
      updated_at: now,
    },
  });
  const digest = createHmac("sha256", WEBHOOK_SECRET)
    .update(payload)
    .digest("hex");
  const response = await fetch(
    `http://127.0.0.1:${String(WEBHOOK_PORT)}/foreman/webhooks`,
    {
      method: "POST",
      redirect: "error",
      body: payload,
      headers: {
        "content-type": "application/json",
        "x-github-event": "issues",
        "x-github-delivery": randomUUID(),
        "x-hub-signature-256": `sha256=${digest}`,
      },
    },
  );
  if (!response.ok)
    throw new PublicFailure(
      `foremand refused the webhook with ${String(response.status)}`,
    );
  await until(`issue #${String(number)} to be ready`, async () => {
    const plan = await foremanJson(["plan", FIXTURE_REPO]);

    return rows(plan, "ready").some(
      (issue) => issue.number === number && issue.admitted === true,
    );
  });
}

export const capabilityFile = (account: LaneAccount) =>
  `/Users/Shared/foreman/caches/${account}/foreman-e2e-capability`;

export async function launchLane(
  host: Host,
  issue: number,
  { account, script }: { account: LaneAccount; script: string },
): Promise<Lane> {
  await seedIssue(host, issue);
  const route = account === "routed" ? ROUTED_ROUTE : "claude";
  const report = await foremanJson([
    "launch",
    FIXTURE_REPO,
    String(issue),
    "--account",
    account,
    "--route",
    route,
    "--env",
    `FOREMAN_E2E_LANE=${script}`,
    "--env",
    `FOREMAN_E2E_REPO=${FIXTURE_REPO}`,
    "--env",
    `FOREMAN_E2E_CAPABILITY_FILE=${capabilityFile(account)}`,
  ]);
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

const onIssue = (command: string, { issue }: Lane, flags: string[] = []) =>
  foremanJson([command, FIXTURE_REPO, String(issue), ...flags]);

export const stopLane = (lane: Lane) => onIssue("stop", lane);

export async function reclaimLane(lane: Lane): Promise<Fields | undefined> {
  await onIssue("retire", lane, ["--founder"]);
  const report = await foremanJson(["verify", FIXTURE_REPO]);

  return rows(report, "verified").find(
    ({ attempt_id }) => attempt_id === lane.attemptId,
  );
}

export async function withLane<T>(
  lane: Lane,
  work: () => Promise<T>,
): Promise<T> {
  let finished = false;
  try {
    const result = await work();
    finished = true;

    return result;
  } finally {
    if (!finished) await stopLane(lane).catch(() => null);
  }
}
