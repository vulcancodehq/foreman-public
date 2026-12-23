import assert from "node:assert/strict";
import type { Command } from "../release.ts";
import { peeledTagCommit, readGitHub } from "./github-api.ts";
import {
  latestRelease,
  measureRelease,
  releaseById,
  type Release,
} from "./github-release.ts";
import type { BaselineTransition } from "./release-records.ts";

const isOlder = (tag: string, than: string) =>
  tag.localeCompare(than, "en", { numeric: true }) < 0;

function describeBaseline(cmd: Command, release: Release): BaselineTransition {
  assert.match(release.tag, /^v\d+\.\d+\.\d+$/);
  const baseline = {
    tag: release.tag,
    release_id: release.id,
    peeled_commit_sha: peeledTagCommit(
      (path) => readGitHub(cmd, path),
      release.tag,
    ),
    assets: measureRelease(cmd, release),
  };

  return release.immutable
    ? { mode: "immutable", immutable: true, ...baseline }
    : { mode: "last_mutable_baseline", immutable: false, ...baseline };
}

/** Records the current `latest` release, which must be older than the candidate. */
export function resolveBaseline(
  cmd: Command,
  tag: string,
  latest = latestRelease(cmd),
): BaselineTransition {
  if (!latest)
    return {
      mode: "none",
      tag: null,
      release_id: null,
      immutable: null,
      peeled_commit_sha: null,
      assets: [],
    };
  assert.ok(
    isOlder(latest.tag, tag),
    `${tag} is superseded: ${latest.tag} is already the latest release`,
  );

  return describeBaseline(cmd, latest);
}

/**
 * Requires the recorded baseline to be unchanged. Once the candidate itself is
 * `latest`, its baseline is compared by release ID instead.
 */
export function assertBaseline(
  cmd: Command,
  tag: string,
  recorded: BaselineTransition,
): void {
  const latest = latestRelease(cmd);
  if (latest?.tag === tag && recorded.mode === "none") return;
  assert.deepEqual(
    latest?.tag === tag && recorded.mode !== "none"
      ? describeBaseline(cmd, releaseById(cmd, recorded.release_id))
      : resolveBaseline(cmd, tag, latest),
    recorded,
    `The baseline release changed after ${tag} was published`,
  );
}
