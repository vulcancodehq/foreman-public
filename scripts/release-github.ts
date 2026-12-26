import assert from "node:assert/strict";
import { jsonRecord } from "./distribution/json.ts";
import { GIT_SHA_RE, hasHttpStatus } from "./packaging/github-api.ts";
import { DEFAULT_REPO } from "./packaging/homebrew.ts";
import {
  matching,
  nonNegativeInteger,
  optionalText,
  positiveInteger,
  rows,
  text,
  type Fields,
} from "./packaging/json-fields.ts";
import type { Command } from "./release.ts";

const RUN_JQ =
  "{id, status, conclusion, created_at, run_started_at, updated_at, head_sha, display_title}";
const JOBS_JQ =
  "{total_count, jobs: [.jobs[] | {name, status, conclusion, started_at, completed_at}]}";

export type StageStatus =
  "waiting" | "in_progress" | "success" | "failed" | "skipped";

export interface Job {
  name: string;
  status: StageStatus;
  started: number | null;
  completed: number | null;
}

export interface Run {
  id: number;
  status: StageStatus;
  url: string;
  title: string;
  head: string;
  created: number;
  started: number;
  updated: number;
}

function conclude(fields: Fields): StageStatus {
  if (text(fields, "status") !== "completed") return "in_progress";
  const conclusion = text(fields, "conclusion");
  if (conclusion === "skipped") return "skipped";

  return ["success", "neutral"].includes(conclusion) ? "success" : "failed";
}

function time(fields: Fields, key: string): number {
  const value = Date.parse(text(fields, key));
  assert.ok(!Number.isNaN(value), `Invalid ${key}`);

  return value;
}

function parseRun(repo: string, fields: Fields): Run {
  const id = positiveInteger(fields, "id");
  const started = fields.run_started_at ? "run_started_at" : "created_at";

  return {
    id,
    status: conclude(fields),
    url: `https://github.com/${repo}/actions/runs/${id}`,
    title: optionalText(fields, "display_title") ?? "",
    head: matching(fields, "head_sha", GIT_SHA_RE),
    created: time(fields, "created_at"),
    started: time(fields, started),
    updated: time(fields, "updated_at"),
  };
}

export function ifPresent<T>(read: () => T): T | null {
  try {
    return read();
  } catch (error) {
    if (hasHttpStatus(error, 404)) return null;
    throw error;
  }
}

export function githubReader(cmd: Command) {
  const objects = new Map<string, Fields>();

  const get = (repo: string, path: string, jq = "."): Fields =>
    jsonRecord(
      JSON.parse(cmd("gh", ["api", `repos/${repo}/${path}`, "--jq", jq])),
    );

  const object = (path: string): Fields => {
    const found = objects.get(path) ?? get(DEFAULT_REPO, path);
    objects.set(path, found);

    return found;
  };

  return {
    cmd,
    get,
    object,
    runs: (repo: string, workflow: string, query = ""): Run[] =>
      rows(
        get(
          repo,
          `actions/workflows/${workflow}/runs?per_page=100${query}`,
          `{workflow_runs: [.workflow_runs[] | ${RUN_JQ}]}`,
        ),
        "workflow_runs",
      ).map((fields) => parseRun(repo, fields)),
    run: (repo: string, id: number) =>
      ifPresent(() => parseRun(repo, get(repo, `actions/runs/${id}`, RUN_JQ))),
    jobs(repo: string, run: Run | null): Job[] {
      if (!run) return [];
      const page = get(
        repo,
        `actions/runs/${run.id}/jobs?per_page=100`,
        JOBS_JQ,
      );
      const jobs = rows(page, "jobs");
      assert.ok(
        nonNegativeInteger(page, "total_count") <= jobs.length,
        `Job listing of ${run.url} is truncated`,
      );

      return jobs.map((job) => ({
        name: text(job, "name"),
        status: conclude(job),
        started: job.started_at ? time(job, "started_at") : null,
        completed: job.completed_at ? time(job, "completed_at") : null,
      }));
    },
  };
}

export type Reader = ReturnType<typeof githubReader>;
