# feat(supervision): orchestrate configured diag.pr_check runs automatically in foremand

## What changed

Foreman automatically dispatches configured PR checks for same-repository heads targeting the default branch. The diagnostic runner uses one isolated checkout for frozen setup and ordered commands. Updated and closed PRs cancel superseded jobs, and the watch stream reports when jobs start or are held.

## Why

Repository-configured diagnostics can run as PRs arrive and during catch-up without a manual invocation.

## Decisions

Foreman reads policy from the pinned default-branch commit and retains per-head execution outcomes for deduplication. The diagnostic socket verifies the peer and enforces the execution limit.
