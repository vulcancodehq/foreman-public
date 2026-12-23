import { appendFileSync } from "node:fs";
import { basename } from "node:path";

/** Carries only text and numbers that this suite defines, so CI may print its message. */
export class PublicFailure extends Error {}

export type ExitStatus =
  number | "timeout" | "interrupted" | "signal" | "error";

export class CommandFailure extends PublicFailure {
  readonly status: ExitStatus;

  constructor(program: string, status: ExitStatus) {
    const name = basename(program);
    super(
      `${/^[a-z][a-z-]{0,30}$/.test(name) ? name : "a command"} ended with ${String(status)}`,
    );
    this.status = status;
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
