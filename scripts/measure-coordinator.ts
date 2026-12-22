import { readFile } from "node:fs/promises";
import { parseArgs } from "node:util";
import { analyze } from "./measure-coordinator/analysis.ts";
import { humanReport } from "./measure-coordinator/report.ts";
import {
  parseTranscript,
  TranscriptError,
} from "./measure-coordinator/transcript.ts";

const usage =
  "Usage: pnpm measure:coordinator <transcript> --baseline <path> [--json]";

function options(args: string[]) {
  try {
    const { positionals, values, tokens } = parseArgs({
      args,
      allowPositionals: true,
      tokens: true,
      options: { baseline: { type: "string" }, json: { type: "boolean" } },
    });
    const [transcript] = positionals;
    const flags = tokens.flatMap((token) =>
      token.kind === "option" ? [token.name] : [],
    );
    if (
      positionals.length !== 1 ||
      !transcript ||
      !values.baseline ||
      flags.length !== new Set(flags).size
    )
      return;

    return {
      transcript,
      baseline: values.baseline,
      json: values.json === true,
    };
  } catch {
    return;
  }
}

const defaultDeps = {
  readFile: (path: string): Promise<Buffer> => readFile(path),
  out: (line: string) => console.log(line),
  error: (line: string) => console.error(line),
};

async function loadTranscript(path: string, deps: typeof defaultDeps) {
  let bytes: Buffer;
  try {
    bytes = await deps.readFile(path);
  } catch {
    deps.error(`${path}: unreadable file`);

    return;
  }
  try {
    return parseTranscript(bytes);
  } catch (error) {
    reportError(deps.error, path, error);

    return;
  }
}

function reportError(
  print: typeof defaultDeps.error,
  path: string,
  error: unknown,
): void {
  const detail =
    error instanceof TranscriptError ? error.reason : "invalid transcript";
  const line =
    error instanceof TranscriptError && error.line ? `:${error.line}` : "";
  print(`${path}${line}: ${detail}`);
}

export async function run(args: string[], deps = defaultDeps): Promise<number> {
  const inputs = options(args);
  if (!inputs) {
    deps.error(usage);

    return 2;
  }
  const transcript = await loadTranscript(inputs.transcript, deps);
  if (!transcript) return 2;
  const baseline = await loadTranscript(inputs.baseline, deps);
  if (!baseline) return 2;
  let report: ReturnType<typeof analyze>;
  try {
    report = analyze(transcript, baseline.calls[0]);
  } catch (error) {
    reportError(deps.error, inputs.transcript, error);

    return 2;
  }
  deps.out(inputs.json ? JSON.stringify(report) : humanReport(report));

  return 0;
}

if (import.meta.main) process.exitCode = await run(process.argv.slice(2));
