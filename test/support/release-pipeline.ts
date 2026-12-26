import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { mirrorBuildTitle } from "../../scripts/mirror-ci-poll.ts";
import { rows, type Fields } from "../../scripts/packaging/json-fields.ts";
import { RELEASE_TARGETS } from "../../scripts/packaging/homebrew.ts";
import type { PromotionRecord } from "../../scripts/packaging/promotion-record.ts";
import {
  releaseAssetNames,
  type CandidatePublicationRecord,
  type DraftIntentRecord,
} from "../../scripts/packaging/release-records.ts";
import {
  releaseStatus,
  type StatusHost,
} from "../../scripts/release-status.ts";
import type { Command } from "../../scripts/release.ts";
import { hostRelease, type HostRelease } from "./release-host.ts";
import { mirrorProvenance, noBaseline } from "./release-publication.ts";
import { httpError } from "./release-state-ref.ts";

export const TAG = "v1.2.3";
export const VIEWER_RUN = "e2e-run-1798238988168-a899ce96c34b";
export const IDS = { release: 100, build: 200, verify: 300, promote: 400 };
const START = Date.UTC(2026, 11, 23, 10);
const HEAD = "1".repeat(40);

export const minute = (value: number) => START + value * 60_000;

const iso = (value: number) => new Date(minute(value)).toISOString();

export const requestId = (digit: number) =>
  `00000000-0000-4000-8000-00000000000${digit}`;

type Conclusion =
  "success" | "failure" | "skipped" | "cancelled" | null | undefined;

const outcome = (conclusion: Conclusion) => ({
  status: conclusion ? "completed" : "in_progress",
  conclusion: conclusion ?? null,
});

export const job = (
  name: string,
  conclusion?: Conclusion,
  times: number | readonly [number, number] = 0,
) => ({
  name,
  ...outcome(conclusion),
  started_at: iso(typeof times === "number" ? times : times[0]),
  completed_at: typeof times === "number" ? null : iso(times[1]),
});

export const run = (
  id: number,
  [created, updated]: readonly [number, number],
  { conclusion, ...fields }: { conclusion?: Conclusion } & Fields = {},
): Fields => ({
  id,
  ...outcome(conclusion),
  created_at: iso(created),
  run_started_at: iso(created),
  updated_at: iso(updated),
  head_sha: HEAD,
  display_title: "Run",
  ...fields,
});

type VerificationFields = Partial<
  Record<"tag" | "request", string> & { conclusion: Conclusion }
>;

export const verifyRun = (
  id: number,
  times: readonly [number, number],
  { tag = TAG, request = requestId(1), conclusion }: VerificationFields = {},
) =>
  run(id, times, {
    conclusion,
    display_title: `Verify ${tag} promote=true request=${request}`,
  });

const assetRecords = (names: string[]) =>
  [...names].sort().map((name, index) => ({
    name,
    id: index + 1,
    size: 10,
    sha256: "a".repeat(64),
  }));

const header = (tag: string) => ({
  schema_version: 1 as const,
  repository: "vulcancodehq/foreman" as const,
  tag,
  version: tag.slice(1),
  checked_parent_sha: HEAD,
  release_commit_sha: "2".repeat(40),
  tag_object_sha: "3".repeat(40),
  tree_sha: "4".repeat(40),
});

export const publisher = (workflow = "release", run_id = IDS.release) => ({
  workflow: `.github/workflows/${workflow}.yml`,
  run_id,
  run_attempt: 1,
  ref: "refs/heads/main" as const,
  sha: HEAD,
});

export function draftRecord(
  status: DraftIntentRecord["status"],
  tag = TAG,
): DraftIntentRecord {
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  const base = {
    ...header(tag),
    kind: "draft_intent" as const,
    created_at: iso(1),
    updated_at: iso(2),
    publisher: publisher(),
  };
  if (status === "draft_pending")
    return { ...base, status, release_id: null, distribution_assets: [] };
  const ready = {
    ...base,
    release_id: 7,
    distribution_assets: assetRecords(distribution),
  };
  if (status === "draft_ready") return { ...ready, status };

  return {
    ...ready,
    status,
    bypassed: false,
    assets: assetRecords([...native, ...distribution]),
    baseline_transition: noBaseline,
    build_provenance: mirrorProvenance("4".repeat(40), IDS.build),
  };
}

export function candidateRecord(
  status: CandidatePublicationRecord["status"],
  tag = TAG,
): CandidatePublicationRecord {
  const { native, distribution } = releaseAssetNames(tag.slice(1));

  return {
    ...header(tag),
    kind: "candidate_publication",
    request_id: requestId(1),
    published_at: iso(12),
    expires_at: iso(12 + 48 * 60),
    status,
    release_id: 7,
    immutable: true,
    publisher: { ...publisher(), event: "workflow_dispatch" },
    build_provenance: mirrorProvenance("4".repeat(40), IDS.build),
    baseline_transition: noBaseline,
    assets: assetRecords([...native, ...distribution]),
  };
}

const promotionRecord = (route: PromotionRecord["route"]): PromotionRecord => ({
  schema_version: 1,
  kind: "promotion_record",
  repository: "vulcancodehq/foreman",
  tag: TAG,
  version: TAG.slice(1),
  request_id: requestId(1),
  release_id: 7,
  manifest_digest: "b".repeat(64),
  route,
  sandbox_run_id: IDS.verify,
  sandbox_run_attempt: 1,
  sandbox_artifact_id: 9,
  sandbox_artifact_digest: `sha256:${"c".repeat(64)}`,
  promoted_at: iso(21),
  promoter: publisher("promote-release", IDS.promote),
});

export const githubRelease = (
  tag: string,
  fields: Partial<HostRelease> = {},
): HostRelease =>
  hostRelease({
    id: 7,
    tag_name: tag,
    draft: false,
    immutable: true,
    published_at: iso(12),
    assets: assetRecords(
      Object.values(releaseAssetNames(tag.slice(1))).flat(),
    ).map(({ sha256, ...asset }) => ({
      ...asset,
      state: "uploaded",
      digest: `sha256:${sha256}`,
    })),
    ...fields,
  });

export const targets = (conclusion: Conclusion, prefix = "") =>
  RELEASE_TARGETS.map((target) =>
    job(`${prefix}build (${target})`, conclusion),
  );

export const PHASES = [
  "dispatched",
  "draft",
  "building",
  "published",
  "verifying",
  "promoting",
  "promoted",
] as const;

/** Three repositories at one moment of a release, served as `gh api` answers. */
export class FakePipeline {
  records = new Map<string, unknown>();
  releases: HostRelease[] = [githubRelease("v1.2.2", { id: 6 })];
  latest: string | null = "v1.2.2";
  runs: Record<string, Fields[]> = {};
  jobs: Record<number, Fields[]> = {};
  artifacts: string[] = [];
  /** Overrides an answer by endpoint, such as an HTTP error. */
  answers = new Map<string, () => unknown>();
  truncated = false;
  calls: string[][] = [];
  now = minute(22);

  constructor(phase: (typeof PHASES)[number]) {
    this.runs["release.yml"] = [run(IDS.release, [0, 1])];
    this.jobs[IDS.release] = [job("release")];
    for (const step of PHASES.slice(0, PHASES.indexOf(phase) + 1))
      if (step !== "dispatched") this[step]();
  }

  draft() {
    this.records.set(`drafts/${TAG}.json`, draftRecord("draft_ready"));
    this.releases.unshift(
      githubRelease(TAG, { draft: true, immutable: false }),
    );
  }

  publishPending(fields: object = {}) {
    const rec = { ...draftRecord("publish_pending"), ...fields };
    this.records.set(`drafts/${TAG}.json`, rec);
  }

  candidate(fields: object) {
    const rec = { ...candidateRecord("held_prerelease"), ...fields };
    this.records.set(`candidates/${TAG}.json`, rec);
  }

  failRelease(name: string) {
    const failed = run(IDS.release, [0, 13], { conclusion: "failure" });
    this.runs["release.yml"] = [failed];
    this.jobs[IDS.release] = [job(name, "failure")];
  }

  built(conclusion: Conclusion) {
    const fields = { conclusion, display_title: mirrorBuildTitle(TAG) };
    this.runs["build-binaries.yml"] = [run(IDS.build, [2, 10], fields)];
    this.jobs[IDS.build] = targets(conclusion);
  }

  building() {
    this.built(null);
    this.jobs[IDS.release] = [
      job("release", "success"),
      job("release-binaries / mirror-build"),
    ];
  }

  published() {
    this.records.clear();
    this.candidate({});
    this.releases[0] = githubRelease(TAG, { prerelease: true });
    this.runs["release.yml"] = [
      run(IDS.release, [0, 12], { conclusion: "success" }),
    ];
    this.built("success");
    this.jobs[IDS.release] = [
      job("release", "success", [0, 1]),
      job("release-binaries / publish", "success", [10, 12]),
    ];
  }

  /** Adds a newer failed dispatch of the same commit. */
  failBeside() {
    this.runs["release.yml"]?.unshift(
      run(101, [5, 6], { conclusion: "failure" }),
    );
  }

  verifying() {
    this.runs["verify-candidate.yml"] = [verifyRun(IDS.verify, [12, 13])];
    this.jobs[IDS.verify] = [job("triage", "success", 12), job("tier-3")];
    this.artifacts = ["verification-evidence", `${VIEWER_RUN}-triage`];
  }

  verified(conclusion: Conclusion, tier3: Conclusion = conclusion) {
    this.runs["verify-candidate.yml"] = [
      verifyRun(IDS.verify, [12, 20], { conclusion }),
    ];
    this.jobs[IDS.verify] = [
      job("triage", "success", 12),
      job("tier-3", tier3, 13),
      job("evidence", conclusion, 19),
      job("persist-viewer", tier3 === "skipped" ? "skipped" : "success", 19),
      job("alert-hold", conclusion === "success" ? "skipped" : "success", 20),
    ];
  }

  promoting(conclusion?: Conclusion) {
    this.verified("success");
    this.runs["promote-release.yml"] = [
      run(IDS.promote, [20, 21], { conclusion }),
    ];
  }

  promoted(route: PromotionRecord["route"] = "live_run") {
    this.promoting("success");
    if (route === "exemption") this.verified("success", "skipped");
    this.records.set(`candidates/${TAG}.json`, candidateRecord("promoted"));
    this.records.set(`promotions/${requestId(1)}.json`, promotionRecord(route));
    this.releases[0] = githubRelease(TAG);
    this.latest = TAG;
  }

  cmd: Command = (file, args) => {
    assert.equal(file, "gh", `Unexpected ${file}`);
    this.calls.push(args);
    const [api, ...rest] = args;
    assert.equal(api, "api");
    if (rest[0] === "--paginate")
      return this.releases
        .filter(({ prerelease, draft }) => prerelease && !draft)
        .map(({ tag_name }) => `${tag_name}\n`)
        .join("");
    const [path = "", flag, ...jq] = rest;
    assert.ok(
      flag === undefined || (flag === "--jq" && jq.length === 1),
      `Not a plain read: ${args.join(" ")}`,
    );
    const endpoint = path.replace(/^repos\/vulcancodehq\//, "");
    const answer = this.answers.get(endpoint)?.() ?? this.read(endpoint, jq[0]);
    if (answer === null) throw httpError("Not Found", 404);

    return typeof answer === "string" ? answer : JSON.stringify(answer);
  };

  read(endpoint: string, jq = ""): unknown {
    const [resource = "", query] = endpoint.split("?");
    const workflow = /actions\/workflows\/(.+)\/runs$/.exec(resource)?.[1];
    const branch = new URLSearchParams(query).get("branch");

    const isListed = ({ head_branch = "main" }: Fields) =>
      !branch || head_branch === branch;

    if (workflow)
      return { workflow_runs: (this.runs[workflow] ?? []).filter(isListed) };
    const [, id, list] = /\/runs\/(\d+)(?:\/(\w+))?$/.exec(resource) ?? [];
    if (id) return this.readRun(Number(id), list);
    const state = resource.split("/git/")[1];

    return state ? this.readState(state) : this.readRelease(resource, jq);
  }

  readRelease(resource: string, jq: string): unknown {
    const id = resource.replace("foreman/releases", "");
    const { releases } = this;
    if (!id)
      return {
        count: releases.length,
        releases: releases.filter(({ tag_name }) =>
          jq.includes(`"${tag_name}"`),
        ),
      };

    return (
      releases.find((release) =>
        id === "/latest"
          ? release.tag_name === this.latest
          : id === `/${release.id}`,
      ) ?? null
    );
  }

  readRun(id: number, list: string | undefined): unknown {
    const jobs = this.jobs[id] ?? [];
    if (list === "jobs") return { total_count: jobs.length, jobs };
    if (list === "artifacts")
      return { artifacts: this.artifacts.map((name) => ({ name })) };

    const runs = Object.values(this.runs).flat();

    return runs.find((entry) => entry.id === id) ?? null;
  }

  readState(path: string): unknown {
    const files = [...this.records];
    const revision = JSON.stringify(files);

    const sha = (kind: string, value: unknown) =>
      createHash("sha1")
        .update(kind + JSON.stringify(value))
        .digest("hex");

    const [kind, id = ""] = path.split("/");
    if (kind === "ref")
      return files.length ? { object: { sha: sha("commit", revision) } } : null;
    if (kind === "commits") return { tree: { sha: sha("tree", revision) } };
    if (kind === "trees")
      return {
        truncated: this.truncated,
        tree: files.map(([name, value]) => ({
          path: name,
          type: "blob",
          sha: sha("blob", value),
        })),
      };
    const [, record] = files.find(([, v]) => sha("blob", v) === id) ?? [];
    assert.ok(kind === "blobs" && record, `Unexpected read ${path}`);

    return {
      encoding: "base64",
      content: Buffer.from(JSON.stringify(record)).toString("base64"),
    };
  }
}

/** A status host whose sleep advances the fake clock and then runs `tick`. */
export function statusHost(fake: FakePipeline, tick = (_slept: number) => {}) {
  const [out, err, sleeps]: [string[], string[], number[]] = [[], [], []];
  const host: StatusHost = {
    cmd: fake.cmd,
    now: () => fake.now,
    async sleep(ms) {
      sleeps.push(ms);
      fake.now += ms;
      tick(sleeps.length);
    },
    out: (line) => out.push(line),
    err: (line) => err.push(line),
  };

  return { host, out, err, sleeps };
}

export async function status(fake: FakePipeline, args: string[] = [TAG]) {
  const { host, out, err } = statusHost(fake);
  const code = await releaseStatus([...args, "--json"], host);
  assert.equal(out.length, code === 2 ? 0 : 1);

  return { code, err, json: jsonRecord(JSON.parse(out[0] ?? "{}")) };
}

export const stageOf = (json: Fields, name: string) =>
  rows(json, "stages").find((stage) => stage.name === name) ?? {};
