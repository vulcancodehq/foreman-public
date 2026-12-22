# feat(contract): publish a versioned snapshot format for offline lint

## What changed

Documented snapshot format 1 with a JSON Schema and synthetic example. Saved snapshots carry the version, and every `--snapshot` reader validates the same format with precise input errors.

## Why

External tools can generate tracker snapshots for offline lint without depending on Foreman's internal TypeScript interface.

## Decisions

Snapshot compatibility is independent of the tracker contract version. Unversioned snapshots are refused because no external writer has used them.
