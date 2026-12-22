# feat(events): promote v2 watch-event schema, 3-link parity check, and atomic webhook/sync transitions

## What changed

The v2 watch-event schema covers the Rust event stream, with parity checks for the schema, daemon emitters, and coordinator actions. Webhooks and catch-up sync share a persisted watch baseline for pull requests, issue gates, readiness, refinement, pause controls, PR attention, and main and release health. GitHub quota warnings reach repository subscribers through the global stream.

## Why

Missed webhooks and daemon restarts could leave the coordinator unaware of changes it needed to act on.

## Decisions

The first observation of each repository component seeds it silently. Subsequent baseline updates and event inserts commit in one transaction. Quota warnings use the governor's normal reserve. GitHub's reported merge state determines `pr_behind`. The lane and sidecar event types with pending emitters are listed in the parity test.
