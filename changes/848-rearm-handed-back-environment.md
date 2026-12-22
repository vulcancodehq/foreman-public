# feat(supervision): rearm resolved environment hand-backs

## What changed

Add `rearm --environment-resolved --pr <n>` for a handed-back lane with ledger cause `missing_environment` and no surviving lane process. Keep the issue and merge guards, pin the PR head, and leave the ledger and attempt count untouched.

Resume evidence identifies the person-owned environment step and the rearm route. The cause alone no longer asks for a correction to lane work; other recovery rungs retain precedence.

## Why

Resolving a missing environment prerequisite should not require another harness attempt just to arm completed work.
