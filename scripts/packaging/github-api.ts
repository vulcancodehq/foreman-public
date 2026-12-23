import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { jsonRecord } from "../distribution/json.ts";
import type { Command } from "../release.ts";
import { DEFAULT_REPO } from "./homebrew.ts";
import { matching, type Fields } from "./json-fields.ts";

export const GIT_SHA_RE = /^[0-9a-f]{40}$/;

export function readGitHub(cmd: Command, path: string, jq?: string): Fields {
  const projection = jq === undefined ? [] : ["--jq", jq];

  return jsonRecord(
    JSON.parse(
      cmd("gh", ["api", `repos/${DEFAULT_REPO}/${path}`, ...projection]),
    ),
  );
}

export const hasHttpStatus = (error: unknown, ...statuses: number[]) =>
  error instanceof Error &&
  statuses.some((status) => error.message.includes(`(HTTP ${status})`));

/** Returns null only when GitHub answers 404. */
export function readGitHubIfPresent(
  cmd: Command,
  path: string,
  jq?: string,
): Fields | null {
  try {
    return readGitHub(cmd, path, jq);
  } catch (error) {
    if (hasHttpStatus(error, 404)) return null;
    throw error;
  }
}

export function writeGitHub(
  cmd: Command,
  [method, path]: readonly ["POST" | "PATCH", string],
  body: Fields,
): Fields {
  const temp = mkdtempSync(join(tmpdir(), "foreman-github-body-"));
  try {
    const input = join(temp, "body.json");
    writeFileSync(input, JSON.stringify(body));
    const endpoint = `repos/${DEFAULT_REPO}/${path}`;

    return jsonRecord(
      JSON.parse(
        cmd("gh", ["api", "--method", method, endpoint, "--input", input]),
      ),
    );
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

/** Resolves a lightweight or annotated tag to its commit SHA. */
export function peeledTagCommit(
  read: (path: string) => Fields,
  tag: string,
): string {
  let target = jsonRecord(read(`git/ref/tags/${tag}`).object);
  if (target.type === "tag")
    target = jsonRecord(
      read(`git/tags/${matching(target, "sha", GIT_SHA_RE)}`).object,
    );
  if (target.type !== "commit")
    throw new Error(`Tag ${tag} does not resolve to a commit`);

  return matching(target, "sha", GIT_SHA_RE);
}
