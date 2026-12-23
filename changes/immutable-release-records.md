# feat(release): add immutable-safe publication and candidate records

## What changed

Native publication repairs assets only while a release is a draft. Once a release is published, a retry compares all 11 assets with the local build and never uploads to the release or edits it. Different bytes fail and need a new version.

Publication keeps two private records under `refs/foreman/release-state`. `drafts/<tag>.json` is written before the draft is created and lists the verified distribution assets. `publish` refuses a draft that does not match it, and adds the verified assets, baseline and build provenance just before it publishes. An interrupted publication can recover only from that evidence. `candidates/<tag>.json` replaces the draft record once the release is published, with the signed commit, tag and tree, asset digests, build provenance, baseline release and an expiring request ID. The sandbox dispatch carries that request ID.

`publish` runs only from `main` and treats the tag as data. It verifies the tag with the release key pinned on `main`. For public builds, it checks that the public tag has the same tree, accepts only a first-attempt run, downloads each artifact by ID and compares it with its digest.

Dispatch `release-binaries.yml` with `reauthorize_only=true` to renew an expired request ID for a held prerelease without a build. The workflow then sends the new ID to the sandbox itself.

## Why

GitHub Immutable Releases refuses asset uploads after publication, and the previous workflow uploaded on every retry. Candidate verification also needs a trusted record of what was published, and read-only callers cannot see draft releases.

## Decisions

The records live on a Git ref outside branches and tags. It starts no workflow, does not expire, and is readable with `contents: read`.

`publish-release.ts` replaces the inline workflow script. It needs no signing key.

GitHub has no per-attempt artifact listing, so a re-run build is refused. A repair starts a new run.

A candidate is tied to the release that was `latest` when it was published. If `latest` changes in any way, the candidate can no longer be authorized and a new version is needed.
