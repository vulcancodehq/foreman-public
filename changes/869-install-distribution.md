# feat(distribution): fetch and verify portable releases

## What changed

Add `foreman install-distribution` with a read-only preview and explicit `--apply` to fetch, checksum, safely extract and verify the matching portable distribution. Print host installation plans with registered previous releases, leaving their execution to the founder. Reuse the doctor's registered-distribution reader.

## Why

Updating the npm CLI does not update Pair. The command automates the repeated download and verification steps while retaining old releases for rollback.

## Decisions

Use `--release X.Y.Z` for deliberate release selection, following #869 D1; global CLI version handling is unchanged. The checksum checks corruption against the same release, without claiming artifact authentication.
