import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { run as runCommand, type Command } from "./release.ts";
import {
  isActive,
  type Job,
  type Run,
  type StageStatus,
} from "./release-pipeline.ts";

export type ReleaseState =
  "in_progress" | "promoted" | "bypassed" | "held" | "failed";

export interface Stage {
  name: string;
  status: StageStatus;
  detail: string;
  url: string | null;
  duration_ms: number | null;
}

export interface ReleaseStatus {
  tag: string;
  state: ReleaseState;
  reason: string;
  held_prereleases: string[];
  latest_tag: string | null;
  updated_at: string;
  stages: Stage[];
  artifacts_url: string;
}

export function stageDuration(
  run: Run | null | undefined,
  job: Job | null | undefined,
  now: number,
): number | null {
  if (job) {
    if (job.started === null) return null;
    const end = isActive(job) ? now : job.completed;

    return end === null ? null : end - job.started;
  }
  const end = run && isActive(run) ? now : run?.updated;

  return run && end ? end - run.started : null;
}

const MAX_TIMER_MS = 2 ** 31 - 1;

export interface StatusHost {
  cmd: Command;
  now: () => number;
  sleep: (ms: number) => Promise<unknown>;
  out: (line: string) => void;
  err: (line: string) => void;
  tty?: boolean;
  write?: (chunk: string) => void;
  columns?: () => number;
  uuid?: () => string;
}

export const LIVE_HOST: StatusHost = {
  cmd: runCommand,
  now: Date.now,
  sleep: (ms) => delay(ms),
  out: console.log,
  err: console.error,
  tty: Boolean(process.stdout.isTTY && !process.env.CI),
  write: (chunk) => {
    process.stdout.write(chunk);
  },
  columns: () => Number(process.stdout.columns || 0),
};

export const errorMessage = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

export const TIMER_OPTIONS = {
  "interval-ms": { type: "string", default: "15000" },
  "timeout-ms": { type: "string", default: String(45 * 60_000) },
} as const;

export function parseTimers(
  values: Record<keyof typeof TIMER_OPTIONS, string>,
) {
  const read = (key: keyof typeof TIMER_OPTIONS) => {
    const value = values[key];
    assert.ok(
      /^[1-9]\d*$/.test(value) && Number(value) <= MAX_TIMER_MS,
      `--${key} must be a positive integer up to ${MAX_TIMER_MS}`,
    );

    return Number(value);
  };

  return { intervalMs: read("interval-ms"), timeoutMs: read("timeout-ms") };
}

const toDuration = (ms: number | null): string => {
  if (ms === null) return "";
  const s = Math.max(0, Math.round(ms / 1000));

  return ` (${Math.floor(s / 60)}m${String(s % 60).padStart(2, "0")}s)`;
};

export function renderStatus(status: ReleaseStatus, timed = true): string {
  const { tag, state, reason, held_prereleases: held, latest_tag } = status;

  return [
    `${tag}: ${state} (${reason}); latest is ${latest_tag ?? "none"}`,
    ...status.stages.flatMap((entry) => [
      `  ${entry.name.padEnd(17)}${entry.status.padEnd(12)}${entry.detail}${toDuration(timed ? entry.duration_ms : null)}`,
      ...(entry.url ? [`  ${" ".repeat(17)}${entry.url}`] : []),
    ]),
    ...(held.length ? [`Warning: held prereleases: ${held.join(", ")}`] : []),
    ...(state === "held"
      ? [`Retry verification: pnpm release:retry ${tag} --watch`]
      : []),
  ].join("\n");
}

function visualRows(frame: string, columns: number): number {
  const lines = frame.split("\n");
  if (columns <= 0) return lines.length;

  return lines.reduce(
    (sum, line) => sum + Math.max(1, Math.ceil(line.length / columns)),
    0,
  );
}

export interface ScreenWriter {
  tty?: boolean;
  write?: (chunk: string) => void;
  columns?: () => number;
  out: (line: string) => void;
}

export function createStatusPrinter(
  host: ScreenWriter,
  options: { json: boolean; watch: boolean },
) {
  const inPlace = Boolean(
    !options.json && options.watch && host.tty && host.write,
  );
  let printed = "";
  let previousRows = 0;
  let previousColumns = 0;

  return (status: ReleaseStatus) => {
    if (options.json) return;
    if (inPlace) {
      const frame = renderStatus(status);
      const columns = host.columns?.() ?? 0;
      const canRewind =
        columns > 0 && previousRows > 0 && columns === previousColumns;
      const rewind = canRewind ? `\x1b[${previousRows}A\r\x1b[J` : "";
      host.write?.(`${rewind}${frame}\n`);
      previousRows = visualRows(frame, columns);
      previousColumns = columns;

      return;
    }
    const key = renderStatus(status, false);
    if (key !== printed) host.out(renderStatus(status));
    printed = key;
  };
}
