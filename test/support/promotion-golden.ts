import type {
  CandidatePublicationRecord,
  ReleaseAssetRecord,
} from "../../scripts/packaging/release-records.ts";
import { at, candidatePublisher, requestIds } from "./release-publication.ts";

const goldenAsset = (
  name: string,
  id: number,
  digit: string,
): ReleaseAssetRecord => ({
  name,
  id,
  size: id * 10,
  sha256: digit.repeat(64),
});

/** The candidate behind the manifest digest vectors. Its assets are unsorted on purpose. */
export const goldenCandidate: CandidatePublicationRecord = {
  schema_version: 1,
  kind: "candidate_publication",
  repository: "vulcancodehq/foreman",
  tag: "v1.2.3",
  version: "1.2.3",
  request_id: requestIds[0] ?? "",
  published_at: at(1).toISOString(),
  expires_at: at(2).toISOString(),
  status: "held_prerelease",
  release_id: 7,
  immutable: true,
  checked_parent_sha: "1".repeat(40),
  release_commit_sha: "2".repeat(40),
  tag_object_sha: "3".repeat(40),
  tree_sha: "4".repeat(40),
  publisher: candidatePublisher,
  build_provenance: {
    mode: "local_fallback",
    workflow: ".github/workflows/ci.yml",
    run_id: 1,
    run_attempt: 1,
  },
  assets: [
    goldenAsset("release.json", 3, "c"),
    goldenAsset("foreman.rb", 2, "b"),
    goldenAsset("SHA256SUMS", 1, "a"),
  ],
  baseline_transition: {
    mode: "immutable",
    immutable: true,
    tag: "v1.2.2",
    release_id: 5,
    peeled_commit_sha: "5".repeat(40),
    assets: [
      goldenAsset("foreman.rb", 9, "e"),
      goldenAsset("SHA256SUMS", 8, "d"),
    ],
  },
};
