/** Implements a synthetic issue as a lane does: it pushes, opens a pull request and asks for review. */
import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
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
   * waits to be parked, and `hand-back` requests one round that leaves the pull request open and
   * exits once the suite releases the lane. An `idle` lane opens no pull request and only holds its
   * capability.
   */
  after: "hold" | "review" | "hand-back" | "idle";
  requestChanges?: boolean;
  /**
   * Holds the first review until the suite releases the lane. With `split-failure` that review must
   * fail, and after a second release the lane pushes the head that it has reviewed next.
   */
  gate?: "release" | "split-failure";
  /** A resumed lane replaces this pull request on `main`, the commit that it conflicts with. */
  supersedes?: { pull: number; main: string };
  /** A resumed lane pushes a fix for this failed check to its open pull request. */
  repairs?: { pull: number; head: string; base: string; check: string };
}

/** Every stage in which a lane can fail. Public output names no other. */
export const LANE_CODES = [
  "plan_missing",
  "ssh_keygen",
  "git",
  "fetch_main",
  "pair_push",
  "relay_gh",
  "pr_create",
  "capability",
  "pair_review",
  "pair_wait",
  "review_rejected",
  "result_file",
  "unexpected",
] as const;

type LaneCode = (typeof LANE_CODES)[number];

/** How a program ended that has no exit status. */
export const LANE_ENDS = ["timeout", "signal", "error"] as const;

type LaneStatus = number | (typeof LANE_ENDS)[number];

class LaneError extends Error {
  readonly code: LaneCode;
  readonly status: LaneStatus | undefined;

  constructor(code: LaneCode, message: string, status?: LaneStatus) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

/** `error` may hold any text, so it must reach only the private diagnostics. */
export const errorMarker = (error: unknown) => ({
  ...(error instanceof LaneError
    ? { code: error.code, status: error.status }
    : { code: "unexpected" }),
  error: String(error),
});

/** Starts the line in which a lane prints secrets that `foremand` must redact. */
export const LEAK_SENTINEL = "foreman-e2e-leak-sentinel";
/** Synthetic values in the format of real tokens, assembled so that no scanner reports this file. */
export const SYNTHETIC_TOKENS = [
  `ghp_${"a1B2".repeat(9)}`,
  `sk-or-v1-${"0c9d".repeat(16)}`,
] as const;

const PEM_BODY = [1, 2, 3].map((line) => `k3yB0dy${String(line)}`.repeat(8));
/** Every six characters in a row of the key body. Any longer fragment of it holds one of them. */
export const PEM_PARTS = PEM_BODY.flatMap((line) =>
  Array.from(line.slice(5), (_, start) => line.slice(start, start + 6)),
);
const PEM_LABEL = "PRIVATE KEY-----";
const PEM_BEGIN = `-----BEGIN ${PEM_LABEL}`;
const PEM_END = `-----END ${PEM_LABEL}`;
/** `foremand` shortens a tool result only when its record exceeds 64 KiB. */
const OVERSIZED = "x".repeat(64 * 1024);

const toolResult = (result: string) =>
  JSON.stringify({ type: "user", tool_use_result: result });

/**
 * A private key that spans several records of each stream. On stdout, the record that opens it is
 * so long that compaction would cut the opening. The last record holds no key and is shortened.
 */
export const SPLIT_PEM = {
  stderr: [PEM_BEGIN, ...PEM_BODY, PEM_END],
  stdout: [
    ...[`${OVERSIZED}${PEM_BEGIN}`, ...PEM_BODY, PEM_END].map(toolResult),
    toolResult(OVERSIZED),
  ],
} as const;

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

function parseJson(code: LaneCode, json: string): unknown {
  try {
    return JSON.parse(json);
  } catch (error) {
    throw new LaneError(code, String(error));
  }
}

function readPlan(): LanePlan {
  const plan = parseJson("plan_missing", process.env[PLAN_ENV] ?? "null");
  if (!isPlan(plan))
    throw new LaneError("plan_missing", `${PLAN_ENV} holds no lane plan`);

  return plan;
}

export const planEnvironment = (plan: LanePlan) =>
  `${PLAN_ENV}=${JSON.stringify(plan)}`;

export function writeMarker(name: string, value: object): void {
  const target = `.foreman-e2e-${name}.json`;
  writeFileSync(`${target}.tmp`, JSON.stringify(value), { mode: 0o600 });
  renameSync(`${target}.tmp`, target);
}

function endOf(
  error: Error | undefined,
  signal: NodeJS.Signals | null,
): (typeof LANE_ENDS)[number] {
  if (error && "code" in error && error.code === "ETIMEDOUT") return "timeout";

  return signal === null ? "error" : "signal";
}

/** Runs a program and keeps the end of its error output, which reaches only the diagnostics. */
function command(
  code: LaneCode,
  [program, ...args]: readonly [string, ...string[]],
  { cwd, env }: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): string {
  const { status, signal, error, stdout, stderr } = spawnSync(program, args, {
    cwd,
    env: { ...process.env, ...env },
    encoding: "utf8",
    timeout: 90_000,
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (status !== 0)
    throw new LaneError(
      code,
      `${program} ${String(args[0])} ended with ${String(status ?? signal)}: ${stderr ? stderr.slice(-500) : String(error)}`,
      status ?? endOf(error, signal),
    );

  return stdout.trim();
}

function printSecrets(): void {
  console.error(SPLIT_PEM.stderr.join("\n"));
  console.log(SPLIT_PEM.stdout.join("\n"));
  const secrets = [process.env.FOREMAN_LANE_CAP, ...SYNTHETIC_TOKENS];
  console.log(`${LEAK_SENTINEL} ${secrets.join(" ")}`);
}

const git = (...args: string[]) => command("git", ["git", ...args]);

/** Hides the suite's own files from Git, because `foremand` counts them as unfinished work. */
export function ignoreMarkers(gitDir: string): void {
  mkdirSync(join(gitDir, "info"), { recursive: true });
  writeFileSync(`${gitDir}/info/exclude`, "/.foreman-e2e-*\n", { flag: "a" });
}

/** Makes the workspace sign its commits with a key that exists only there. */
function configureIdentity(): void {
  const directory = git("rev-parse", "--absolute-git-dir");
  ignoreMarkers(directory);
  const key = join(directory, "foreman-e2e-key");
  if (!existsSync(key))
    command("ssh_keygen", [
      "/usr/bin/ssh-keygen",
      ..."-q -t ed25519 -C foreman-e2e -N".split(" "),
      "",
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

const gh = (code: LaneCode, ...args: string[]) =>
  command(code, ["foreman", "relay-gh", ...args, "--repo", REPO]);

function pair(
  code: "pair_push" | "pair_review" | "pair_wait",
  ...args: string[]
): Record<string, unknown> {
  const reply = parseJson(code, command(code, ["pair", ...args, "--json"]));
  if (typeof reply !== "object" || reply === null)
    throw new LaneError(code, "Pair printed no JSON object");

  return { ...reply };
}

const options = (values: Record<string, string>) =>
  Object.entries(values).flatMap(([name, value]) => [`--${name}`, value]);

/** Commits locally and publishes the same change through the relay. */
function publish(plan: LanePlan, note: string, expected: string): string {
  const { file, branch, issue, repairs } = plan;
  const original = git("show", `${repairs?.base ?? "HEAD"}:${file}`);
  writeFileSync(file, changedFixture(file, original, note));
  const message = `test: change the fixture for #${String(issue)}`;
  git("add", "--", file);
  git("commit", "--quiet", "--message", message);
  const { oid } = pair(
    "pair_push",
    "push",
    ...options({ repo: REPO, branch, "expected-head": expected, message }),
    ...options({ add: `${file}=${file}` }),
  );
  if (typeof oid !== "string")
    throw new LaneError("pair_push", "Pair pushed no commit");

  return oid;
}

function describe(plan: LanePlan, head: string): string {
  const { issue, file, supersedes, requestChanges = false } = plan;
  const refusesFirstRound =
    requestChanges || (plan.after === "hand-back" && supersedes === undefined);

  return pullBody({
    issue,
    head,
    screens: file.endsWith(".html"),
    notes: [
      ...(refusesFirstRound ? ["FOREMAN_E2E_REVIEW=request-changes-once"] : []),
      ...(plan.gate === "split-failure"
        ? ["FOREMAN_E2E_REVIEW=split-fail-once"]
        : []),
      ...(supersedes === undefined
        ? []
        : [`Supersedes #${String(supersedes.pull)}.`]),
    ],
  });
}

function openPull(plan: LanePlan, head: string): number {
  const url = gh(
    "pr_create",
    "pr",
    "create",
    `--title=test: change the fixture for #${String(plan.issue)}`,
    "--base=main",
    `--head=${plan.branch}`,
    `--body=${describe(plan, head)}`,
  );
  const number = Number(/\/pull\/(\d+)$/.exec(url)?.[1]);
  if (!Number.isSafeInteger(number))
    throw new LaneError("pr_create", "gh opened no pull request");

  return number;
}

function review(
  pull: number,
  { head, base }: { head: string; base: string },
  followUp: readonly string[] = [],
): Record<string, unknown> {
  const started = pair(
    "pair_review",
    "review",
    ...options({ repo: REPO, pr: String(pull), head, base }),
    ...options({ "base-ref": "main" }),
    ...followUp,
  );
  const result = pair(
    "pair_wait",
    "wait",
    ...options({ job: String(started.job_id), "timeout-ms": "60000" }),
  );

  return { ...result, loop_id: started.loop_id };
}

function writeResult(pull: number, notes: string): void {
  const file = process.env.FOREMAN_RESULT ?? process.env.FOREMAN_RESULT_FILE;
  if (!file) throw new LaneError("result_file", "Foreman named no result file");
  const result = JSON.stringify({ outcome: "hand_back", pr: pull, notes });
  try {
    writeFileSync(file, result, { mode: 0o600 });
  } catch (error) {
    throw new LaneError("result_file", String(error));
  }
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
    command("fetch_main", ["git", ...args], { cwd: workspace, env });

  const directory = run(["rev-parse", "--absolute-git-dir"]);
  const config = join(directory, "foreman-e2e-safe.gitconfig");
  const source = realpathSync(mirror);
  try {
    run(["config", "--file", config, "safe.directory", source]);
    const flags =
      "-c protocol.file.allow=always fetch --quiet --no-tags --".split(" ");
    const refspec = "+refs/heads/main:refs/remotes/origin/main";
    run([...flags, source, refspec], { GIT_CONFIG_GLOBAL: config });
  } finally {
    rmSync(config, { force: true });
  }
  const main = run(["rev-parse", "refs/remotes/origin/main"]);
  if (main !== expected)
    throw new LaneError(
      "fetch_main",
      "The mirror's main is not the commit that conflicts",
    );

  return main;
}

/** Uses the lane's capability once and records it for the suite. */
export const recordCapability = () =>
  captureCapability(REPO, CAPABILITY_FILE).catch((error: unknown) => {
    throw new LaneError("capability", String(error));
  });

/** Waits for the suite, and takes its release away so that the lane can wait for another. */
async function released(): Promise<void> {
  while (!existsSync(".foreman-e2e-release")) await delay(200);
  rmSync(".foreman-e2e-release");
}

async function handBackPull(
  pull: number,
  revision: { head: string; base: string },
): Promise<boolean> {
  const reviewed = review(pull, revision);
  if (reviewed.verdict !== "request_changes")
    throw new LaneError(
      "review_rejected",
      "The scripted reviewer did not leave the hand-back pull request open",
    );
  while (!existsSync(".foreman-e2e-release")) await delay(200);
  writeResult(pull, "The pull request is open.");

  return false;
}

const recordEvidence = (plan: LanePlan, pull: number, head: string) =>
  gh("relay_gh", "pr", "edit", String(pull), `--body=${describe(plan, head)}`);

function requireApproval({ verdict }: Record<string, unknown>): void {
  if (verdict !== "approve")
    throw new LaneError(
      "review_rejected",
      "The scripted reviewer did not approve",
    );
}

/** Waits for the plan's gate, and returns the head whose review can pass. */
async function passGate(
  plan: LanePlan,
  pull: number,
  revision: { head: string; base: string },
): Promise<string> {
  if (plan.gate === undefined) return revision.head;
  await released();
  if (plan.gate === "release") return revision.head;
  try {
    review(pull, revision);
  } catch (error) {
    if (!(error instanceof LaneError && error.code === "pair_wait"))
      throw error;
    await released();
    const note = `${plan.note} after a failed review`;
    const head = publish(plan, note, revision.head);
    recordEvidence(plan, pull, head);

    return head;
  }
  throw new LaneError("review_rejected", "The split review did not fail");
}

const CHECK_LOG = ".foreman-e2e-check.log";

/**
 * Pushes a fix to the branch that the workspace still has checked out, and has it reviewed. Pair
 * takes no CI fix for a failed Visual QA, which needs a full review.
 */
function repair(
  plan: LanePlan,
  { pull, head, base, check }: NonNullable<LanePlan["repairs"]>,
): void {
  const fixed = publish(plan, `${plan.note} after a failed check`, head);
  recordEvidence(plan, pull, fixed);
  writeFileSync(CHECK_LOG, `${check} failed on ${head}\n`, { mode: 0o600 });
  const scope = ["--scope", "ci-fix", "--failed-check", check];
  const context = [...scope, "--context-file", CHECK_LOG];
  const followUp = check === "Visual QA" ? [] : context;
  requireApproval(review(pull, { head: fixed, base }, followUp));
}

/** Runs the whole plan. Returns true when the lane must now wait to be stopped. */
export async function implement(): Promise<boolean> {
  const plan = readPlan();
  const { supersedes } = plan;
  printSecrets();
  if (plan.after === "idle") {
    writeMarker("live", await recordCapability());

    return true;
  }
  configureIdentity();
  if (plan.repairs !== undefined) {
    repair(plan, plan.repairs);

    return true;
  }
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
    live: await recordCapability(),
  });
  if (plan.after === "hold") return true;
  if (plan.after === "hand-back" && supersedes === undefined)
    return handBackPull(pull, { head, base });

  head = await passGate(plan, pull, { head, base });
  let reviewed = review(pull, { head, base });
  if (reviewed.verdict === "request_changes") {
    head = publish(plan, `${plan.note} after review`, head);
    recordEvidence(plan, pull, head);
    reviewed = review(pull, { head, base }, [
      "--scope",
      "follow-up",
      "--loop-id",
      String(reviewed.loop_id),
    ]);
  }
  requireApproval(reviewed);
  if (supersedes === undefined) return true;
  writeResult(pull, `Superseded #${String(supersedes.pull)}.`);
  gh("relay_gh", "pr", "close", String(supersedes.pull));

  return false;
}
