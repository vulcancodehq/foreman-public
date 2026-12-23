import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { jsonRecord } from "../distribution/json.ts";
import type { Command } from "../release.ts";
import {
  GIT_SHA_RE,
  hasHttpStatus,
  readGitHub,
  readGitHubIfPresent,
  writeGitHub,
} from "./github-api.ts";
import { matching, rows, type Fields } from "./json-fields.ts";
import {
  parseCandidatePublication,
  parseDraftIntent,
  recordHeader,
  type CandidatePublicationRecord,
  type DraftIntentRecord,
  type DraftProgress,
  type PublisherRun,
  type ReleaseIdentity,
} from "./release-records.ts";

const STATE_REF = "foreman/release-state";
const MAX_ATTEMPTS = 5;

export interface TagState {
  draft: DraftIntentRecord | null;
  candidate: CandidatePublicationRecord | null;
}

export interface ReleaseStateStore {
  read: (tag: string) => TagState;
  /**
   * Commits both records for a tag at once. `next` runs again on the new head
   * after a concurrent update; returning the current state writes nothing.
   */
  update: (tag: string, next: (current: TagState) => TagState) => TagState;
}

interface Head {
  commit: string;
  tree: string;
}

const sha = (fields: Fields) => matching(fields, "sha", GIT_SHA_RE);

const statePaths = (tag: string) => ({
  draft: `drafts/${tag}.json`,
  candidate: `candidates/${tag}.json`,
});

function readHeadCommit(cmd: Command): string | null {
  const ref = readGitHubIfPresent(cmd, `git/ref/${STATE_REF}`);

  return ref && sha(jsonRecord(ref.object));
}

function readHead(cmd: Command): Head | null {
  const commit = readHeadCommit(cmd);
  if (!commit) return null;

  return {
    commit,
    tree: sha(jsonRecord(readGitHub(cmd, `git/commits/${commit}`).tree)),
  };
}

function readState(cmd: Command, tag: string, head: Head | null): TagState {
  if (!head) return { draft: null, candidate: null };
  const paths = statePaths(tag);
  const listing = readGitHub(
    cmd,
    `git/trees/${head.tree}?recursive=1`,
    `{truncated, files: [.tree[] | select(.type == "blob" and (.path == ${JSON.stringify(paths.draft)} or .path == ${JSON.stringify(paths.candidate)})) | {path, sha}]}`,
  );
  assert.equal(listing.truncated, false, "Release state listing is truncated");
  const files = rows(listing, "files");

  const read = <T extends { tag: string }>(
    path: string,
    parse: (value: unknown) => T,
  ): T | null => {
    const file = files.find((entry) => entry.path === path);
    if (!file) return null;
    const blob = readGitHub(cmd, `git/blobs/${sha(file)}`);
    assert.ok(blob.encoding === "base64" && typeof blob.content === "string");
    const record = parse(
      JSON.parse(Buffer.from(blob.content, "base64").toString("utf8")),
    );
    assert.equal(record.tag, tag, `${path} records another tag`);

    return record;
  };

  return {
    draft: read(paths.draft, parseDraftIntent),
    candidate: read(paths.candidate, parseCandidatePublication),
  };
}

function changedEntries(
  cmd: Command,
  tag: string,
  [current, desired]: readonly [TagState, TagState],
): Fields[] {
  const paths = statePaths(tag);

  return (["draft", "candidate"] as const)
    .filter((kind) => !isDeepStrictEqual(current[kind], desired[kind]))
    .map((kind) => {
      const record = desired[kind];
      const entry = { path: paths[kind], mode: "100644", type: "blob" };
      if (!record) return { ...entry, sha: null };
      assert.equal(record.tag, tag, `${paths[kind]} records another tag`);
      const blob = writeGitHub(cmd, ["POST", "git/blobs"], {
        content: `${JSON.stringify(record, null, 2)}\n`,
        encoding: "utf-8",
      });

      return { ...entry, sha: sha(blob) };
    });
}

function commitEntries(
  cmd: Command,
  head: Head | null,
  [message, entries]: readonly [string, Fields[]],
): boolean {
  const tree = writeGitHub(cmd, ["POST", "git/trees"], {
    ...(head ? { base_tree: head.tree } : {}),
    tree: entries,
  });
  const commit = sha(
    writeGitHub(cmd, ["POST", "git/commits"], {
      message,
      tree: sha(tree),
      parents: head ? [head.commit] : [],
    }),
  );

  return advanceRef(cmd, head?.commit ?? null, commit);
}

function advanceRef(
  cmd: Command,
  observed: string | null,
  commit: string,
): boolean {
  try {
    if (observed)
      writeGitHub(cmd, ["PATCH", `git/refs/${STATE_REF}`], {
        sha: commit,
        force: false,
      });
    else
      writeGitHub(cmd, ["POST", "git/refs"], {
        ref: `refs/${STATE_REF}`,
        sha: commit,
      });

    return true;
  } catch (error) {
    if (!hasHttpStatus(error, 409, 422)) throw error;
    const current = readHeadCommit(cmd);
    if (current === null || current === observed) throw error;

    return false;
  }
}

function updateOnce(
  cmd: Command,
  tag: string,
  next: (current: TagState) => TagState,
): TagState | null {
  const head = readHead(cmd);
  const current = readState(cmd, tag, head);
  const { draft, candidate } = next(current);
  const desired = {
    draft: draft && parseDraftIntent(draft),
    candidate: candidate && parseCandidatePublication(candidate),
  };
  const entries = changedEntries(cmd, tag, [current, desired]);
  const status = (draft ?? candidate)?.status ?? "cleared";
  const moved =
    !entries.length || commitEntries(cmd, head, [`${tag}: ${status}`, entries]);

  return moved ? desired : null;
}

/** Private release records under a ref outside branches and tags. */
export function releaseStateStore(cmd: Command): ReleaseStateStore {
  return {
    read: (tag) => readState(cmd, tag, readHead(cmd)),
    update: (tag, next) => {
      for (let attempt = 0; attempt < MAX_ATTEMPTS; attempt++) {
        const state = updateOnce(cmd, tag, next);
        if (state) return state;
      }
      throw new Error(
        `Release state for ${tag} kept moving after ${MAX_ATTEMPTS} attempts`,
      );
    },
  };
}

export interface DraftIntent {
  tag: string;
  identity: ReleaseIdentity;
  progress: DraftProgress;
}

export type DraftIntentWriter = (intent: DraftIntent) => void;

/** Keeps `created_at` across retries so an overdue draft keeps its age. */
export function draftIntentWriter(
  store: ReleaseStateStore,
  { workflow, run_id, run_attempt, ref, sha: head }: PublisherRun,
  now: () => Date,
): DraftIntentWriter {
  return ({ tag, identity, progress }) => {
    const updated_at = now().toISOString();
    store.update(tag, ({ draft, candidate }) => ({
      candidate,
      draft: {
        ...recordHeader(tag, identity),
        kind: "draft_intent",
        created_at: draft?.created_at ?? updated_at,
        updated_at,
        publisher: { workflow, run_id, run_attempt, ref, sha: head },
        ...progress,
      },
    }));
  };
}
