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
import { expectFields, matching, rows, type Fields } from "./json-fields.ts";
import {
  parsePromotionRecord,
  type PromotionRecord,
} from "./promotion-record.ts";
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

export interface RequestState {
  candidate: CandidatePublicationRecord | null;
  promotion: PromotionRecord | null;
}

type StateRecords = TagState & RequestState;

interface StateKey {
  tag: string;
  requestId?: string;
}

export interface ReleaseStateStore {
  read: (tag: string) => TagState;
  /** Reads a candidate with the receipt that already consumed `requestId`, if any. */
  readRequest: (tag: string, requestId: string) => RequestState;
  /**
   * Commits both records for a tag at once. `next` runs again on the new head
   * after a concurrent update; returning the current state writes nothing.
   */
  update: (tag: string, next: (current: TagState) => TagState) => TagState;
  /** Consumes `requestId` once, committing its receipt with the promoted candidate. */
  recordPromotion: (
    tag: string,
    requestId: string,
    receipt: (candidate: CandidatePublicationRecord) => PromotionRecord,
  ) => void;
}

interface Head {
  commit: string;
  tree: string;
}

const sha = (fields: Fields) => matching(fields, "sha", GIT_SHA_RE);

const statePaths = ({ tag, requestId }: StateKey) => ({
  draft: `drafts/${tag}.json`,
  candidate: `candidates/${tag}.json`,
  ...(requestId ? { promotion: `promotions/${requestId}.json` } : {}),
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

function readState(
  cmd: Command,
  key: StateKey,
  head: Head | null,
): StateRecords {
  if (!head) return { draft: null, candidate: null, promotion: null };
  const paths = statePaths(key);
  const wanted = Object.values(paths).map((path) => JSON.stringify(path));
  const listing = readGitHub(
    cmd,
    `git/trees/${head.tree}?recursive=1`,
    `{truncated, files: [.tree[] | select(.type == "blob" and (.path | IN(${wanted.join(", ")}))) | {path, sha}]}`,
  );
  assert.equal(listing.truncated, false, "Release state listing is truncated");
  const files = rows(listing, "files");

  const read = <T extends { tag: string }>(
    path: string | undefined,
    parse: (value: unknown) => T,
  ): T | null => {
    const file = files.find((entry) => entry.path === path);
    if (!file) return null;
    const blob = readGitHub(cmd, `git/blobs/${sha(file)}`);
    assert.ok(blob.encoding === "base64" && typeof blob.content === "string");
    const record = parse(
      JSON.parse(Buffer.from(blob.content, "base64").toString("utf8")),
    );
    assert.equal(record.tag, key.tag, `${path} records another tag`);

    return record;
  };

  return {
    draft: read(paths.draft, parseDraftIntent),
    candidate: read(paths.candidate, parseCandidatePublication),
    promotion: read(paths.promotion, parsePromotionRecord),
  };
}

function changedEntries(
  cmd: Command,
  key: StateKey,
  [current, desired]: readonly [StateRecords, StateRecords],
): Fields[] {
  const paths = statePaths(key);

  return (["draft", "candidate", "promotion"] as const)
    .filter((kind) => !isDeepStrictEqual(current[kind], desired[kind]))
    .map((kind) => {
      const record = desired[kind];
      const entry = { path: paths[kind], mode: "100644", type: "blob" };
      if (!record) return { ...entry, sha: null };
      assert.equal(record.tag, key.tag, `${paths[kind]} records another tag`);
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

type NextState = (current: StateRecords) => StateRecords;

function updateOnce(
  cmd: Command,
  key: StateKey,
  next: NextState,
): StateRecords | null {
  const head = readHead(cmd);
  const current = readState(cmd, key, head);
  const { draft, candidate, promotion } = next(current);
  const desired = {
    draft: draft && parseDraftIntent(draft),
    candidate: candidate && parseCandidatePublication(candidate),
    promotion: promotion && parsePromotionRecord(promotion),
  };
  const entries = changedEntries(cmd, key, [current, desired]);
  const status = (draft ?? candidate)?.status ?? "cleared";
  const message = `${key.tag}: ${status}`;
  const moved = !entries.length || commitEntries(cmd, head, [message, entries]);

  return moved ? desired : null;
}

function commitState(
  cmd: Command,
  key: StateKey,
  next: NextState,
): StateRecords {
  for (let attempt = 0; attempt < MAX_ATTEMPTS; attempt++) {
    const state = updateOnce(cmd, key, next);
    if (state) return state;
  }
  throw new Error(
    `Release state for ${key.tag} kept moving after ${MAX_ATTEMPTS} attempts`,
  );
}

const tagState = ({ draft, candidate }: TagState): TagState => ({
  draft,
  candidate,
});

/** Private release records under a ref outside branches and tags. */
export function releaseStateStore(cmd: Command): ReleaseStateStore {
  return {
    read: (tag) => tagState(readState(cmd, { tag }, readHead(cmd))),
    readRequest(tag, requestId) {
      const key = { tag, requestId };
      const { candidate, promotion } = readState(cmd, key, readHead(cmd));

      return { candidate, promotion };
    },
    update: (tag, next) =>
      tagState(
        commitState(cmd, { tag }, (current) => ({
          ...next(tagState(current)),
          promotion: null,
        })),
      ),
    recordPromotion(tag, requestId, receipt) {
      const key = { tag, requestId };
      commitState(cmd, key, ({ draft, candidate, promotion: used }) => {
        assert.equal(used, null, `Request ${requestId} was already used`);
        assert.ok(candidate, `${tag} has no candidate record`);
        expectFields(`The candidate record of ${tag}`, candidate, {
          status: "held_prerelease",
          request_id: requestId,
        });
        const promotion = receipt(candidate);
        assert.equal(
          promotion.request_id,
          requestId,
          `The receipt of ${requestId} records another request`,
        );

        return {
          draft,
          candidate: { ...candidate, status: "promoted" },
          promotion,
        };
      });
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
