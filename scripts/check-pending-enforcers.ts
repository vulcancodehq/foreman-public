import { execFile } from "node:child_process";
import { readFile } from "node:fs/promises";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

export class GhError extends Error {
  readonly status?: number;

  constructor(message: string, status?: number) {
    super(message);
    this.name = "GhError";
    this.status = status;
  }
}

async function fetchIssueState(
  repo: string,
  number: number,
): Promise<{ state: "OPEN" | "CLOSED" }> {
  try {
    const { stdout } = await execFileAsync(
      "gh",
      ["api", `repos/${repo}/issues/${number}`, "--jq", ".state"],
      { timeout: 30_000 },
    );
    const state = stdout.trim().toUpperCase();
    if (state !== "OPEN" && state !== "CLOSED")
      throw new GhError(`unexpected issue state for #${number}: ${state}`);

    return { state };
  } catch (error) {
    if (error instanceof GhError) throw error;
    const detail =
      error instanceof Error &&
      "stderr" in error &&
      typeof error.stderr === "string"
        ? error.stderr.trim() || error.message
        : String(error);
    const statusMatch = /\bHTTP (\d{3})\b/.exec(detail);
    throw new GhError(detail, statusMatch ? Number(statusMatch[1]) : undefined);
  }
}

type IssueState = "OPEN" | "CLOSED" | "MISSING";
interface Row {
  rule: string;
  enforcer: string;
  issue: number | null;
}

interface Finding extends Row {
  reason: "malformed" | "closed" | "missing";
}

function rows(text: string): Row[] {
  return text
    .split("\n")
    .filter(
      (line) => line.startsWith("| ") && !/^\| (?:Rule|[-:]+)\s*\|/.test(line),
    )
    .map((line) => {
      const cells = line
        .split(/(?<!\\)\|/)
        .slice(1, -1)
        .map((cell) => cell.replace(/\\\|/g, "|").replace(/\s+/g, " ").trim());
      const [rule, enforcer] = cells;
      if (cells.length !== 2 || !rule || !enforcer)
        throw new Error(`Expected Rule and Enforcer cells: ${line}`);
      const match = /^pending: #([1-9]\d*)$/.exec(enforcer);
      const issue = match ? Number(match[1]) : null;

      return {
        rule,
        enforcer,
        issue: issue !== null && Number.isSafeInteger(issue) ? issue : null,
      };
    });
}

/** Dependency-injection seam: decides findings from table text and supplied GitHub issue states. */
export function checkPendingEnforcers(
  text: string,
  states: ReadonlyMap<number, IssueState>,
): Finding[] {
  return rows(text).flatMap<Finding>((row) => {
    if (!row.enforcer.startsWith("pending:")) return [];
    if (row.issue === null) return [{ ...row, reason: "malformed" }];
    const state = states.get(row.issue);
    if (state === undefined) throw new Error(`Missing state for #${row.issue}`);
    if (state === "OPEN") return [];

    return [
      {
        ...row,
        reason: state === "CLOSED" ? "closed" : "missing",
      },
    ];
  });
}

function isValidRepoSlug(repo: string): boolean {
  if (!/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repo)) return false;

  return repo
    .split("/")
    .every((segment) => segment !== "." && segment !== "..");
}

/** Dependency-injection seam: supplies checkout text, GitHub issue reads and output for the maintenance entry point. */
export async function run(
  args: string[],
  deps = {
    readTable: () =>
      readFile(
        new URL(
          "../skills/foreman-coordinator/references/enforcers.md",
          import.meta.url,
        ),
        "utf8",
      ),
    fetchIssue: fetchIssueState,
    out: (line: string) => console.log(line),
    error: (line: string) => console.error(line),
  },
): Promise<number> {
  const repo = args[0] ?? "vulcancodehq/foreman";
  if (args.length > 1 || !isValidRepoSlug(repo)) {
    deps.error("usage: node scripts/check-pending-enforcers.ts [owner/repo]");

    return 2;
  }
  try {
    const text = await deps.readTable();
    const pending = rows(text).filter((row) =>
      row.enforcer.startsWith("pending:"),
    );
    const states = new Map<number, IssueState>();
    for (const issue of new Set(
      pending.flatMap((row) => (row.issue === null ? [] : [row.issue])),
    )) {
      try {
        states.set(issue, (await deps.fetchIssue(repo, issue)).state);
      } catch (error) {
        if (!(error instanceof GhError) || error.status !== 404) throw error;
        states.set(issue, "MISSING");
      }
    }
    const findings = checkPendingEnforcers(text, states);
    for (const finding of findings) {
      deps.out(`${finding.reason}: ${finding.enforcer} — ${finding.rule}`);
    }
    deps.out(
      `${findings.length} finding(s) in ${pending.length} pending row(s).`,
    );

    return findings.length ? 1 : 0;
  } catch (error) {
    deps.error(error instanceof Error ? error.message : String(error));

    return 2;
  }
}

if (import.meta.main) process.exitCode = await run(process.argv.slice(2));
