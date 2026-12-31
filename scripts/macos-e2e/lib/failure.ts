import { appendFileSync } from "node:fs";
import { basename } from "node:path";

/** Carries only text and numbers that this suite defines, so CI may print its message. */
export class PublicFailure extends Error {}

export type ExitStatus =
  number | "timeout" | "interrupted" | "signal" | "error";

/** Every code that a failed `foreman` command may print and that public output may repeat. */
const WIRE_CODES = [
  "backend_error",
  "broker_error",
  "browser_error",
  "cancelled",
  "capability_error",
  "capability_revoked",
  "capture_failed",
  "concurrency_limit",
  "conflict",
  "daemon_restarted",
  "disallowed_operation",
  "evidence_error",
  "forbidden",
  "forbidden_override",
  "git_error",
  "github_error",
  "image_error",
  "incomplete_review",
  "internal_error",
  "invalid_input",
  "invalid_json",
  "invalid_params",
  "invalid_request",
  "invalid_state",
  "io_error",
  "job_conflict",
  "not_configured",
  "not_found",
  "not_implemented",
  "outside_goal",
  "page_too_small",
  "payload_too_large",
  "qa_error",
  "rate_limited",
  "recipe_invalid",
  "repo_not_allowed",
  "roles_file",
  "scope_mismatch",
  "shutting_down",
  "stale_pr",
  "store_error",
  "timeout",
  "token_issue_failed",
  "unauthorized_capability",
  "unavailable",
  "unknown_op",
  "unsupported_version",
  "upstream_error",
  "vision_failed",
  "workspace_error",
] as const;

type WireCode = (typeof WIRE_CODES)[number];

/** The suite's own names for a `concurrency_limit` that host pressure causes. */
export type PressureCode = "pressure_warn" | "pressure_critical";

export type PublicCode = WireCode | PressureCode;

export const wireCode = (value: unknown): WireCode | undefined =>
  WIRE_CODES.find((code) => code === value);

export class CommandFailure extends PublicFailure {
  readonly status: ExitStatus;
  readonly code: PublicCode | undefined;

  constructor(program: string, status: ExitStatus, code?: PublicCode) {
    const name = basename(program);
    super(
      `${/^[a-z][a-z-]{0,30}$/.test(name) ? name : "a command"} ended with ${String(status)}${code === undefined ? "" : ` (${code})`}`,
    );
    this.status = status;
    this.code = code;
  }
}

const FRAME_RE =
  /^\s+at .*\/scripts\/macos-e2e\/((?:lib|loopback|scenarios)\/[a-z-]+|run)\.ts:(\d{1,4}):\d+\)?$/;
const MAX_FRAMES = 3;

function sourceLines(error: Error): string {
  const { message, stack = "" } = error;
  const start = stack.indexOf(message);
  if (start < 0) return "";
  const frames = stack
    .slice(start + message.length)
    .split("\n")
    .flatMap((line) => {
      const [, file, number] = FRAME_RE.exec(line) ?? [];

      return file && number && file !== "lib/process"
        ? [`${file}:${number}`]
        : [];
    });

  return frames.length > 0
    ? ` at ${frames.slice(0, MAX_FRAMES).join(" < ")}`
    : "";
}

/** Describes any thrown value without repeating text that this suite did not define. */
export function publicMessage(error: unknown): string {
  if (!(error instanceof Error)) return "unexpected failure";
  const message =
    error instanceof PublicFailure ? error.message : "unexpected failure";

  return `${message}${sourceLines(error)}`;
}

const MAX_DIAGNOSTIC = 4_000;
let diagnosticsFile: string | undefined;

/** Selects the private file that receives raw output. CI must never print or upload it. */
export function keepDiagnosticsIn(path: string): void {
  diagnosticsFile = path;
}

/** Never throws, so that a full disk cannot replace the failure that it describes. */
export function recordDiagnostic(subject: string, detail: unknown): void {
  if (diagnosticsFile === undefined) return;
  const text = String(JSON.stringify(detail)).slice(0, MAX_DIAGNOSTIC);
  const line = `${JSON.stringify({ subject, detail: text })}\n`;
  try {
    appendFileSync(diagnosticsFile, line, { mode: 0o600 });
  } catch {
    diagnosticsFile = undefined;
  }
}
