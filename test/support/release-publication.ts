import assert from "node:assert/strict";
import {
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { RELEASE_TARGETS } from "../../scripts/packaging/homebrew.ts";
import { rows } from "../../scripts/packaging/json-fields.ts";
import {
  publishRelease,
  type PublicationOptions,
  type PublicationSource,
} from "../../scripts/packaging/publish-release.ts";
import {
  parseDraftIntent,
  recordHeader,
  releaseAssetNames,
  type BuildProvenance,
  type CandidatePublicationRecord,
  type DraftIntentRecord,
  type ReleaseIdentity,
} from "../../scripts/packaging/release-records.ts";
import {
  releaseStateStore,
  type TagState,
} from "../../scripts/packaging/release-state.ts";
import { releaseMain, run, type Command } from "../../scripts/release.ts";
import {
  hostRelease,
  releaseHost,
  sha256,
  type HostFaults,
  type HostRelease,
} from "./release-host.ts";
import { exec, fixture, signingKey, type Fixture } from "./release-repo.ts";

export const releaseTag = "v0.1.0";
export const draftPath = `drafts/${releaseTag}.json`;
export const candidatePath = `candidates/${releaseTag}.json`;
export const baselineTag = "v0.0.9";
export const assetNames = releaseAssetNames("0.1.0");
export const publisherRun = {
  workflow: ".github/workflows/ci.yml",
  run_id: 77,
  run_attempt: 2,
  ref: "refs/heads/main" as const,
  sha: "f".repeat(40),
};
export const candidatePublisher = { ...publisherRun, event: "push" as const };
export const requestIds = [1, 2, 3].map(
  (n) => `00000000-0000-4000-8000-00000000000${n}`,
);

export const at = (hour: number) => new Date(Date.UTC(2026, 11, 23, hour));

export type Host = ReturnType<typeof releaseHost>;

export const assetRecords = (host: Host, tag: string) =>
  host.catalog
    .find(tag)
    .assets.map(({ name, id, size, digest }) => ({
      name,
      id,
      size,
      sha256: digest?.slice(7) ?? "",
    }))
    .sort((a, b) => (a.name < b.name ? -1 : 1));

export function taggedIdentity(f: Fixture) {
  const resolve = (peel: string) => f.git("rev-parse", `${releaseTag}${peel}`);

  return {
    checked_parent_sha: resolve("^{commit}^"),
    release_commit_sha: resolve("^{commit}"),
    tag_object_sha: resolve(""),
    tree_sha: resolve("^{tree}"),
  };
}

export const mirrorProvenance = (mirror_tree_sha: string, mirror_run_id = 42) =>
  ({
    mode: "mirror",
    mirror_repo: "vulcancodehq/foreman-public",
    mirror_workflow: ".github/workflows/build-binaries.yml",
    mirror_run_id,
    mirror_run_attempt: 1,
    mirror_event: "push",
    mirror_tag_sha: "c".repeat(40),
    mirror_tree_sha,
    artifacts: RELEASE_TARGETS.map((target, index) => ({
      name: `native-${target}`,
      id: index + 1,
      digest: `sha256:${"e".repeat(64)}`,
    })),
  }) satisfies BuildProvenance;

const [archive = "", checksum = ""] = assetNames.distribution;

export const distributionFiles = (content: string) =>
  [
    [archive, content],
    [checksum, `${sha256(content)}  ${archive}\n`],
  ] as const;

function stageDraft(
  host: Host,
  directory: string,
  identity: ReleaseIdentity,
): DraftIntentRecord {
  for (const name of assetNames.native)
    writeFileSync(join(directory, name), name);
  host.tags.set(releaseTag, { type: "tag", sha: identity.tag_object_sha });
  host.catalog.releases.push(hostRelease({ id: 7, tag_name: releaseTag }));
  for (const [name, text] of [
    ...distributionFiles("distribution"),
    ["release.json", "{}\n"] as const,
  ])
    host.catalog.attach(releaseTag, name, Buffer.from(text));
  const draft: DraftIntentRecord = {
    ...recordHeader(releaseTag, identity),
    kind: "draft_intent",
    status: "draft_ready",
    created_at: at(1).toISOString(),
    updated_at: at(1).toISOString(),
    publisher: publisherRun,
    release_id: 7,
    distribution_assets: assetRecords(host, releaseTag),
  };
  releaseStateStore(host.command).update(releaseTag, withDraft(draft));

  return draft;
}

function cachedGit(host: Host, outputs: Map<string, string>): Command {
  return (file, args, cwd) => {
    if (file !== "git") return host.command(file, args, cwd);
    if (args.includes("HEAD")) return run(file, args, cwd);
    const call = args.slice(args[0] === "-c" ? 2 : 0).join(" ");
    const output = outputs.get(call) ?? run(file, args, cwd);
    outputs.set(call, output);

    return output;
  };
}

/** Signs a release with a key that its own tree pins, and returns that checkout. */
export function alternateRelease(f: Fixture, tag: string): string {
  const checkout = join(f.directory, "alternate");
  const key = join(f.directory, "alternate-key");
  const version = tag.slice(1);
  f.git("worktree", "add", "--detach", checkout, "main");
  const pinned = join(checkout, ".github/release-signing.pub");
  writeFileSync(pinned, signingKey(key));

  const signed = (...args: string[]) =>
    exec(
      checkout,
      "git",
      "-c",
      "gpg.format=ssh",
      "-c",
      `user.signingkey=${key}`,
      ...args,
    );

  signed("commit", "-aqS", "-m", "ci: pin another key");
  const manifest = join(checkout, "package.json");
  const source = readFileSync(manifest, "utf8");
  writeFileSync(manifest, source.replace('"0.1.0"', JSON.stringify(version)));
  writeFileSync(join(checkout, "CHANGELOG.md"), `# Changelog\n\n${tag}\n`);
  signed("commit", "-aqS", "-m", `chore(release): ${version}`);
  signed("tag", "-s", tag, "-m", `Release ${version}`);

  return checkout;
}

/** One signed tag shared by publications, each against its own synthetic GitHub. */
export async function publicationLab() {
  const f = fixture();
  const key = readFileSync(join(f.directory, "signing-key.pub"), "utf8");
  const pinned = f.change(".github/release-signing.pub", key, "ci: pin key");
  f.git("push", "origin", "main");
  await releaseMain(f.source, pinned, () => null);
  f.git("config", "--unset", "gpg.ssh.allowedSignersFile");
  f.git("config", "--unset", "gpg.format");
  const identity = taggedIdentity(f);
  const provenance = mirrorProvenance(identity.tree_sha);
  const gitOutputs = new Map<string, string>();

  const setup = (faults: HostFaults = {}) => {
    const host = releaseHost(faults);
    const dir = mkdtempSync(join(f.directory, "native-"));
    const draft = stageDraft(host, dir, identity);
    const clock = { hour: 10 };
    const cmd = cachedGit(host, gitOutputs);
    let requests = 0;

    const publish = (overrides: Partial<PublicationOptions> = {}) => {
      host.log.length = 0;

      return publishRelease({
        tag: releaseTag,
        source: { mode: "build", dir, provenance },
        publisher: candidatePublisher,
        promotionGate: undefined,
        cwd: f.source,
        cmd,
        store: releaseStateStore(host.command),
        now: () => at(clock.hour),
        uuid: () => requestIds[requests++] ?? "",
        ...overrides,
      });
    };

    return {
      host,
      cmd,
      dir,
      draft,
      clock,
      publish,
      release: host.catalog.find(releaseTag),
      candidate: () => host.state.files()[candidatePath],
      setState: (next: (current: TagState) => TagState) =>
        releaseStateStore(host.command).update(releaseTag, next),
    };
  };

  return { f, identity, provenance, setup };
}

export type Lab = Awaited<ReturnType<typeof publicationLab>>;
export type Publication = ReturnType<Lab["setup"]>;

export const pendingDraft = (
  draft: DraftIntentRecord,
  version: string,
): DraftIntentRecord => ({
  ...draft,
  tag: `v${version}`,
  version,
  status: "draft_pending",
  distribution_assets: [],
});

export const withDraft =
  (draft: DraftIntentRecord) =>
  ({ candidate }: TagState): TagState => ({ draft, candidate });

export const noBaseline: CandidatePublicationRecord["baseline_transition"] = {
  mode: "none",
  tag: null,
  release_id: null,
  immutable: null,
  peeled_commit_sha: null,
  assets: [],
};

export function addBaseline(
  { host }: Publication,
  release: Partial<Pick<HostRelease, "id" | "tag_name" | "immutable">> = {},
): HostRelease {
  const baseline = hostRelease({
    id: 5,
    tag_name: baselineTag,
    draft: false,
    ...release,
  });
  const { tag_name: tag } = baseline;
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  host.catalog.replace(baseline);
  host.tags.set(tag, { type: "commit", sha: "d".repeat(40) });
  for (const name of [...native, ...distribution])
    host.catalog.attach(tag, name, Buffer.from(`${tag} ${name}`));
  host.catalog.promote(tag);

  return baseline;
}

export const reauthorize: PublicationSource = { mode: "reauthorize" };

export const incompleteUploads = [
  { state: "starter", size: 0 },
  { state: "starter", size: 1 },
  { state: "uploaded", size: 0 },
];

const alterFirst =
  (change: object) =>
  ({ assets }: HostRelease) => {
    Object.assign(assets[0] ?? {}, change);
  };

const linked = (name: string) => (directory: string) => {
  renameSync(join(directory, name), join(directory, "target"));
  symlinkSync("target", join(directory, name));
};

const removed = (name: string) => (directory: string) =>
  rmSync(join(directory, name));

export const draftFaults: Record<string, HostFaults> = {
  "stray asset": {
    uploaded: ({ assets }) =>
      assets.push({
        id: 1,
        name: "stray.txt",
        state: "uploaded",
        size: 1,
        digest: null,
      }),
  },
  "native digest": {
    uploaded: ({ assets }) =>
      Object.assign(assets.at(-1) ?? {}, { digest: `sha256:${sha256("x")}` }),
  },
  "published during upload": {
    uploaded: (release) => (release.draft = false),
  },
  "mismatched archive": {
    downloaded: (directory) => writeFileSync(join(directory, archive), "stale"),
  },
  "missing archive": { downloaded: removed(archive) },
  "missing checksum": { downloaded: removed(checksum) },
  "linked archive": { downloaded: linked(archive) },
  "linked checksum": { downloaded: linked(checksum) },
  ...Object.fromEntries(
    [...assetNames.native, ...assetNames.distribution].map((name) => [
      `missing ${name}`,
      {
        uploaded: (release: HostRelease) => {
          release.assets = release.assets.filter(
            (asset) => asset.name !== name,
          );
        },
      },
    ]),
  ),
  ...Object.fromEntries(
    incompleteUploads.map((upload) => [
      `${upload.state} with size ${upload.size}`,
      { uploaded: alterFirst(upload) },
    ]),
  ),
};

const refusedDraft =
  (change: Partial<DraftIntentRecord>) =>
  ({ setState }: Publication) =>
    setState(({ draft, candidate }) => ({
      draft: parseDraftIntent({ ...draft, ...change }),
      candidate,
    }));

/** States in which `publish` must not touch the draft at all. */
export const untrustedDrafts: Record<string, (p: Publication) => void> = {
  "missing record": ({ setState }) =>
    setState(({ candidate }) => ({ draft: null, candidate })),
  "pending record": ({ draft, setState }) =>
    setState(withDraft(pendingDraft(draft, "0.1.0"))),
  "another release ID": refusedDraft({ release_id: 8 }),
  "another checked parent": refusedDraft({
    checked_parent_sha: "9".repeat(40),
  }),
  "another release commit": refusedDraft({
    release_commit_sha: "9".repeat(40),
  }),
  "another tag object": refusedDraft({ tag_object_sha: "9".repeat(40) }),
  "another tree": refusedDraft({ tree_sha: "9".repeat(40) }),
};

/** Changes one recorded SHA-256 and nothing else in the record or the release. */
export const changeRecordedHash =
  (list: "distribution_assets" | "assets", name: string) =>
  ({ setState }: Publication) =>
    setState(({ draft, candidate }) => {
      const recorded = jsonRecord(structuredClone(draft));
      const asset = rows(recorded, list).find((item) => item.name === name);
      assert.ok(asset);
      assert.notEqual(asset.sha256, "0".repeat(64));
      Object.assign(asset, { sha256: "0".repeat(64) });

      return { draft: parseDraftIntent(recorded), candidate };
    });

/** Distribution changes that stay consistent with GitHub's own digests. */
export const replacedDistributions: Record<string, (p: Publication) => void> = {
  "archive and checksum": ({ host }) => {
    for (const [name, text] of distributionFiles("another build"))
      host.catalog.attach(releaseTag, name, Buffer.from(text));
  },
  "archive alone": ({ host }) =>
    host.catalog.attach(releaseTag, archive, Buffer.from("another build")),
  receipt: ({ host }) =>
    host.catalog.attach(releaseTag, "release.json", Buffer.from("[]\n")),
  "same bytes under another asset ID": ({ host }) =>
    host.catalog.attach(releaseTag, "release.json", Buffer.from("{}\n")),
};

/** Release changes that every retry, renewal and recovery must refuse. */
export const driftedReleases: Record<string, (p: Publication) => void> = {
  "missing asset": ({ release }) => release.assets.pop(),
  "asset ID": ({ release }) => alterFirst({ id: 99 })(release),
  "asset digest": ({ release }) =>
    alterFirst({ digest: `sha256:${sha256("x")}` })(release),
  "moved tag": ({ host }) =>
    host.tags.set(releaseTag, { type: "tag", sha: "9".repeat(40) }),
  "unannotated tag": ({ host, draft }) =>
    host.tags.set(releaseTag, { type: "commit", sha: draft.tag_object_sha }),
};

/** Changes to the baseline release itself, whichever release is `latest`. */
export const changedBaselines: Record<string, (p: Publication) => void> = {
  "baseline bytes": ({ host }) =>
    host.catalog.attach(baselineTag, "foreman.rb", Buffer.from("replaced")),
  "baseline now immutable": ({ host }) =>
    (host.catalog.find(baselineTag).immutable = true),
  "baseline commit": ({ host }) =>
    host.tags.set(baselineTag, { type: "commit", sha: "9".repeat(40) }),
};

/** Changes to which release is `latest` while the candidate is held. */
export const movedBaselines: Record<string, (p: Publication) => void> = {
  "baseline recreated under its tag": (p) => addBaseline(p, { id: 6 }),
  "latest disappeared": ({ host }) => (host.catalog.latest = undefined),
  "latest moved to another older release": (p) =>
    addBaseline(p, { id: 6, tag_name: "v0.0.10" }),
  "latest is newer": (p) => addBaseline(p, { id: 6, tag_name: "v0.10.0" }),
};

/** Local build changes that a retry with build output must refuse. */
export const driftedBuilds: Record<string, (p: Publication) => void> = {
  "native size": ({ dir }) => writeFileSync(join(dir, "foreman.rb"), "changed"),
  "same-size native bytes": ({ dir }) =>
    writeFileSync(join(dir, "foreman.rb"), "foreman.py"),
  "native bytes without a published digest"({ dir, release }) {
    writeFileSync(join(dir, "foreman.rb"), "foreman.py");
    for (const asset of release.assets) asset.digest = null;
  },
};
