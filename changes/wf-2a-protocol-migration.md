# feat(protocol): add inert workflow capability grants, lanes migration, and sidecar ping flags

## What changed

Lane capability claims and lane records can carry a list of workflow file grants, each with an exact `.github/workflows/` path and a tier. The list holds at most 16 unique, sorted paths. Migration `0025_lane_workflow_grants` adds a nullable column for it to `lanes`.

`broker.ping`, `relay.ping`, `reviewer.ping` and `qa.ping` report `workflow_claims_supported: true`. No lane receives a grant yet.

## Why

Every daemon must be able to read the new claims before the broker issues any workflow grant. Shipping the readers first lets hosts upgrade without interrupting running lanes.

## Decisions

- Empty grants are left out of the token, so ordinary tokens keep their exact v1 bytes and older daemons still accept them.
- A lane row with corrupt or invalid grants fails to load instead of being read as having no grants or wider ones.
- `broker.ping` keeps its minimal reply for lane accounts and reports the flag only to the other roles.
- After migration 0025 is applied, this release is the oldest one that can open the database. Earlier releases refuse it with `MigrationOrderInvalid`.
