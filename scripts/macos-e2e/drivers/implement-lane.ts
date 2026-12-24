/** Implements a synthetic issue as a lane does: it pushes, opens a pull request and asks for review. */
import { spawnSync } from "node:child_process";
import {
  existsSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { changedFixture, pullBody } from "./fixture-change.ts";
import { captureCapability } from "./isolation-probes.ts";

export interface LanePlan {
  issue: number;
  branch: string;
  file: string;
  note: string;
  /**
   * What follows the pull request. `hold` leaves the review to the suite, `review` asks for it and
   * waits to be parked, and `hand-back` exits once the suite releases the lane. An `idle` lane
   * opens no pull request and only holds its capability.
   */
  after: "hold" | "review" | "hand-back" | "idle";
  requestChanges?: boolean;
  /** A resumed lane replaces this pull request on `main`, the commit that it conflicts with. */
  supersedes?: { pull: number; main: string };
}

/** Starts the line in which a lane prints secrets that `foremand` must redact. */
export const LEAK_SENTINEL = "foreman-e2e-leak-sentinel";
/** Synthetic values in the format of real tokens, assembled so that no scanner reports this file. */
export const SYNTHETIC_TOKENS = [
  `ghp_${"a1B2".repeat(9)}`,
  `sk-or-v1-${"0c9d".repeat(16)}`,
] as const;

const PLAN_ENV = "FOREMAN_E2E_PLAN";
const {
  FOREMAN_E2E_REPO: REPO = "",
  FOREMAN_E2E_MIRROR: MIRROR = "",
  FOREMAN_E2E_CAPABILITY_FILE: CAPABILITY_FILE = "",
} = process.env;

const PLAN_KEYS = ["issue", "branch", "file", "note", "after"];

const isPlan = (value: unknown): value is LanePlan =>
  typeof value === "object" &&
  value !== null &&
  PLAN_KEYS.every((key) => key in value);

function readPlan(): LanePlan {
  const plan: unknown = JSON.parse(process.env[PLAN_ENV] ?? "null");
  if (!isPlan(plan)) throw new Error(`${PLAN_ENV} holds no lane plan`);

  return plan;
}

export const planEnvironment = (plan: LanePlan) =>
  `${PLAN_ENV}=${JSON.stringify(plan)}`;

export function writeMarker(name: string, value: object): void {
  const target = `.foreman-e2e-${name}.json`;
  writeFileSync(`${target}.tmp`, JSON.stringify(value), { mode: 0o600 });
  renameSync(`${target}.tmp`, target);
}

/** Runs a program and keeps the end of its error output, which reaches only the diagnostics. */
function command(
  program: string,
  args: readonly string[],
  { cwd, env }: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): string {
  const { status, stdout, stderr } = spawnSync(program, args, {
    cwd,
    env: { ...process.env, ...env },
    encoding: "utf8",
    timeout: 90_000,
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (status !== 0)
    throw new Error(
      `${program} ${String(args[0])} ended with ${String(status)}: ${stderr.slice(-500)}`,
    );

  return stdout.trim();
}

function printSecrets(): void {
  const secrets = [process.env.FOREMAN_LANE_CAP, ...SYNTHETIC_TOKENS];
  console.log(`${LEAK_SENTINEL} ${secrets.join(" ")}`);
}

const git = (...args: string[]) => command("git", args);

/** Makes the workspace sign its commits with a key that exists only there. */
function configureIdentity(): void {
  const key = join(git("rev-parse", "--absolute-git-dir"), "foreman-e2e-key");
  if (!existsSync(key))
    command("/usr/bin/ssh-keygen", [
      "-q",
      "-t",
      "ed25519",
      "-N",
      "",
      "-C",
      "foreman-e2e",
      "-f",
      key,
    ]);
  for (const [name, value] of [
    ["user.name", "Foreman E2E Lane"],
    ["user.email", "lane@example.test"],
    ["user.signingkey", key],
    ["gpg.format", "ssh"],
    ["commit.gpgsign", "true"],
  ] as const)
    git("config", "--local", name, value);
}

const gh = (...args: string[]) =>
  command("foreman", ["relay-gh", ...args, "--repo", REPO]);

function pair(...args: string[]): Record<string, unknown> {
  const reply: unknown = JSON.parse(command("pair", [...args, "--json"]));
  if (typeof reply !== "object" || reply === null)
    throw new Error("Pair printed no JSON object");

  return { ...reply };
}

/** Commits locally and publishes the same change through the relay. */
function publish(plan: LanePlan, note: string, expected: string): string {
  const { file, branch, issue } = plan;
  writeFileSync(file, changedFixture(file, git("show", `HEAD:${file}`), note));
  const message = `test: change the fixture for #${String(issue)}`;
  git("add", "--", file);
  git("commit", "--quiet", "--message", message);
  const { oid } = pair(
    "push",
    "--repo",
    REPO,
    "--branch",
    branch,
    "--expected-head",
    expected,
    "--message",
    message,
    "--add",
    `${file}=${file}`,
  );
  if (typeof oid !== "string") throw new Error("Pair pushed no commit");

  return oid;
}

function describe(plan: LanePlan, head: string): string {
  const { issue, file, supersedes, requestChanges = false } = plan;

  return pullBody({
    issue,
    head,
    screens: file.endsWith(".html"),
    notes: [
      ...(requestChanges ? ["FOREMAN_E2E_REVIEW=request-changes-once"] : []),
      ...(supersedes === undefined
        ? []
        : [`Supersedes #${String(supersedes.pull)}.`]),
    ],
  });
}

function openPull(plan: LanePlan, head: string): number {
  const url = gh(
    "pr",
    "create",
    `--title=test: change the fixture for #${String(plan.issue)}`,
    "--base=main",
    `--head=${plan.branch}`,
    `--body=${describe(plan, head)}`,
  );
  const number = Number(/\/pull\/(\d+)$/.exec(url)?.[1]);
  if (!Number.isSafeInteger(number))
    throw new Error("gh opened no pull request");

  return number;
}

function review(
  pull: number,
  { head, base }: { head: string; base: string },
  loop?: unknown,
): Record<string, unknown> {
  const started = pair(
    "review",
    "--repo",
    REPO,
    "--pr",
    String(pull),
    "--head",
    head,
    "--base",
    base,
    "--base-ref",
    "main",
    ...(typeof loop === "string"
      ? ["--scope", "follow-up", "--loop-id", loop]
      : []),
  );
  const result = pair(
    "wait",
    "--job",
    String(started.job_id),
    "--timeout-ms",
    "60000",
  );

  return { ...result, loop_id: started.loop_id };
}

function writeResult(pull: number, notes: string): void {
  const file = process.env.FOREMAN_RESULT ?? process.env.FOREMAN_RESULT_FILE;
  if (!file) throw new Error("Foreman named no result file");
  writeFileSync(
    file,
    JSON.stringify({ outcome: "hand_back", pr: pull, notes }),
    { mode: 0o600 },
  );
}

/**
 * Fetches main from the founder's mirror, as a lane does after a conflict. Git clears `-c` settings
 * before it starts `git-upload-pack`, so only a configuration file can trust the mirror.
 */
export function fetchMain(
  workspace: string,
  mirror: string,
  expected: string,
): string {
  const run = (args: readonly string[], env?: NodeJS.ProcessEnv) =>
    command("git", args, { cwd: workspace, env });

  const directory = run(["rev-parse", "--absolute-git-dir"]);
  const config = join(directory, "foreman-e2e-safe.gitconfig");
  const source = realpathSync(mirror);
  try {
    run(["config", "--file", config, "safe.directory", source]);
    const refspec = "+refs/heads/main:refs/remotes/origin/main";
    run(
      [
        "-c",
        "protocol.file.allow=always",
        "fetch",
        "--quiet",
        "--no-tags",
        "--",
        source,
        refspec,
      ],
      { GIT_CONFIG_GLOBAL: config },
    );
  } finally {
    rmSync(config, { force: true });
  }
  const main = run(["rev-parse", "refs/remotes/origin/main"]);
  if (main !== expected)
    throw new Error("The mirror's main is not the commit that conflicts");

  return main;
}

/** Runs the whole plan. Returns true when the lane must now wait to be stopped. */
export async function implement(): Promise<boolean> {
  const plan = readPlan();
  const { supersedes } = plan;
  printSecrets();
  if (plan.after === "idle") {
    writeMarker("live", await captureCapability(REPO, CAPABILITY_FILE));

    return true;
  }
  configureIdentity();
  const base =
    supersedes === undefined
      ? git("rev-parse", "HEAD")
      : fetchMain(process.cwd(), MIRROR, supersedes.main);
  git("switch", "--quiet", "--create", plan.branch, base);
  let head = publish(plan, plan.note, base);
  const pull = openPull(plan, head);
  writeMarker("pull", {
    pull,
    head,
    live: await captureCapability(REPO, CAPABILITY_FILE),
  });
  if (plan.after === "hold") return true;
  if (plan.after === "hand-back" && supersedes === undefined) {
    while (!existsSync(".foreman-e2e-release")) await delay(200);
    writeResult(pull, "The pull request is open.");

    return false;
  }

  let reviewed = review(pull, { head, base });
  if (reviewed.verdict === "request_changes") {
    head = publish(plan, `${plan.note} after review`, head);
    gh("pr", "edit", String(pull), `--body=${describe(plan, head)}`);
    reviewed = review(pull, { head, base }, reviewed.loop_id);
  }
  if (reviewed.verdict !== "approve")
    throw new Error("The scripted reviewer did not approve");
  if (supersedes === undefined) return true;
  writeResult(pull, `Superseded #${String(supersedes.pull)}.`);
  gh("pr", "close", String(supersedes.pull));

  return false;
}
