import {
  annotatedSha,
  completed,
  nativeArtifacts,
  nativeFiles,
  repo,
  runSha,
  sha,
  source,
  tag,
  tree,
  zipDigest,
  type Scenario,
} from "./mirror-ci.ts";
import { zipArchive, type ZipEntry } from "./zip.ts";

export const downloadOptions = [
  "download-release",
  `--tag=${tag}`,
  `--run-id=${completed.id}`,
  `--expected-attempt=${completed.run_attempt}`,
  `--expected-sha=${sha}`,
  `--expected-run-sha=${runSha}`,
  `--expected-tree=${tree}`,
  "--expected-event=workflow_dispatch",
];

export const provenance = {
  mode: "mirror",
  mirror_repo: repo,
  mirror_workflow: ".github/workflows/build-binaries.yml",
  mirror_run_id: 42,
  mirror_run_attempt: 1,
  mirror_event: "workflow_dispatch",
  mirror_tag_sha: sha,
  mirror_run_head_sha: runSha,
  mirror_tree_sha: tree,
  artifacts: nativeArtifacts.map(({ name, id, digest }) => ({
    name,
    id,
    digest,
  })),
};

const [first, ...others] = nativeArtifacts;
const annotated = { type: "tag", sha: annotatedSha } as const;

const [files = []] = nativeFiles;
const [archive, checksum] = files;

const repacked = (entries: (ZipEntry | undefined)[]): Scenario => {
  const zip = zipArchive(entries.filter((entry) => entry !== undefined));

  return {
    zip,
    artifacts: [{ ...first, digest: zipDigest(zip) }, ...others],
  };
};

export const acceptedBuilds: Record<string, Scenario> = {
  "lightweight tag": {},
  "annotated tag": { ref: annotated },
  "unrelated artifact": {
    artifacts: [{ ...first, name: "build-log" }, ...nativeArtifacts],
  },
};

export const tagPushBuild: Scenario = {
  run: {
    event: "push",
    head_sha: sha,
    display_title: "chore(mirror): release",
  },
  artifacts: nativeArtifacts.map((item) => ({
    ...item,
    workflow_run: { id: completed.id, head_sha: sha },
  })),
};

const foreignRuns: Record<string, unknown> = {
  "no run": undefined,
  "a null run": null,
  "a malformed run": "malformed",
  "a run without an ID": { head_sha: runSha },
  "a run without a commit": { id: completed.id },
  "another run": { id: 41, head_sha: runSha },
  "another commit": { id: completed.id, head_sha: source },
  "the tag commit": { id: completed.id, head_sha: sha },
};

/** Builds in which one required artifact does not prove that the verified run made it. */
export const foreignArtifactBuilds = Object.entries(foreignRuns).flatMap(
  ([name, workflow_run]) =>
    nativeArtifacts.map((artifact, index): [string, Scenario] => [
      `${artifact.name} of ${name}`,
      {
        artifacts: nativeArtifacts.map((item, i) =>
          i === index ? { ...artifact, workflow_run } : item,
        ),
      },
    ]),
);

export const refusedBuilds: Record<string, Scenario> = {
  "wrong tag SHA": { ref: { type: "commit", sha: source } },
  "wrong peeled SHA": {
    ref: annotated,
    peeled: { type: "commit", sha: source },
  },
  "wrong tag tree": { taggedTree: source },
  "answer for another run": { run: { id: 41 } },
  "wrong run SHA": { run: { head_sha: source } },
  "run on the tag commit": { run: { head_sha: sha } },
  "run for another tag": {
    run: { display_title: "Build Native Binaries v1.2.4" },
  },
  "run without a title": { run: { display_title: undefined } },
  "tag push run": { run: { event: "push" } },
  "wrong workflow path": { run: { path: ".github/workflows/ci.yml" } },
  "pull request run": { run: { event: "pull_request" } },
  "ongoing run": { run: { status: "in_progress" } },
  "failed run": { run: { conclusion: "failure" } },
  "re-run build": { run: { run_attempt: 2 } },
  "missing artifact": { artifacts: others },
  "duplicate artifact": {
    artifacts: [...nativeArtifacts, { ...first, id: 9 }],
  },
  "expired artifact": { artifacts: [{ ...first, expired: true }, ...others] },
  "invalid artifact digest": {
    artifacts: [{ ...first, digest: "sha256:beef" }, ...others],
  },
  "null artifact digest": {
    artifacts: [{ ...first, digest: null }, ...others],
  },
  "missing artifact digest": {
    artifacts: [{ ...first, digest: undefined }, ...others],
  },
  "ZIP digest mismatch": { zip: zipArchive([...files].reverse()) },
  "not a ZIP": {
    zip: Buffer.from("text"),
    artifacts: [
      { ...first, digest: zipDigest(Buffer.from("text")) },
      ...others,
    ],
  },
  "ZIP without the checksum": repacked([archive]),
  "ZIP with an extra file": repacked([
    ...files,
    { name: "extra", content: "x" },
  ]),
  "ZIP with a duplicate file": repacked([...files, archive]),
  "ZIP path traversal": repacked([
    archive,
    { name: `../${checksum?.name}`, content: "x" },
  ]),
  "ZIP absolute path": repacked([
    archive,
    { name: `/${checksum?.name}`, content: "x" },
  ]),
  "ZIP symlink": repacked([
    archive,
    { name: checksum?.name ?? "", content: "/etc/passwd", mode: 0o120777 },
  ]),
};
