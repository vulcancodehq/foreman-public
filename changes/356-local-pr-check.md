# feat(checks): validate PR heads locally with trusted App results

## What changed

Add opt-in `pr_check` configuration, isolated ordered command execution, machine-wide slots, recoverable ledger ownership, trusted App check-run publication and deterministic watch integration. Human PRs can use `run-pr-check` explicitly.

## Why

PR-gated repositories need commit-bound local validation without hosted PR-check minutes. Missing isolation, interruptions and stale evidence remain unverified.

## Decisions

Use the existing diagnostic account boundary and pin commands to default-branch configuration. Foreman's own PR gates and hosted main health checks stay as declared by the founder.
