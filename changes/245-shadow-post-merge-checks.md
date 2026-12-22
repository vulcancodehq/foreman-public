# feat(checks): run post-merge checks in shadow mode

## What changed

Add `foreman run-check`, a deterministic recipe runner with isolated worktrees, local result and evidence records, crash recovery, and shadow status rows.

## Why

A merged issue can now run its declared verification check without making that result a launch gate or changing GitHub state.

## Decisions

Reject recipes that request powerful credentials until an execution boundary exists. Keep evidence and logs in the local state directory after cleanup. Synthetic repository tests cover outcomes, stale results, crash recovery, and process cleanup.
