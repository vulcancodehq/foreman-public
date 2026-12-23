import {
  annotatedSha,
  completed,
  nativeArtifacts,
  nativeFiles,
  repo,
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
  `--expected-tree=${tree}`,
  "--expected-event=push",
];

export const provenance = {
  mode: "mirror",
  mirror_repo: repo,
  mirror_workflow: ".github/workflows/build-binaries.yml",
  mirror_run_id: 42,
  mirror_run_attempt: 1,
  mirror_event: "push",
  mirror_tag_sha: sha,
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
  "repair run": { run: { event: "workflow_dispatch" } },
  "unrelated artifact": {
    artifacts: [{ ...first, name: "build-log" }, ...nativeArtifacts],
  },
  "no artifact run identity": {
    artifacts: nativeArtifacts.map((item) => ({
      ...item,
      workflow_run: undefined,
    })),
  },
};

export const refusedBuilds: Record<string, Scenario> = {
  "wrong tag SHA": { ref: { type: "commit", sha: source } },
  "wrong peeled SHA": {
    ref: annotated,
    peeled: { type: "commit", sha: source },
  },
  "wrong tag tree": { taggedTree: source },
  "wrong run SHA": { run: { head_sha: source } },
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
  "artifact of another run": {
    artifacts: [
      { ...first, workflow_run: { id: 41, head_sha: sha } },
      ...others,
    ],
  },
  "artifact of another commit": {
    artifacts: [
      { ...first, workflow_run: { id: 42, head_sha: source } },
      ...others,
    ],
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
