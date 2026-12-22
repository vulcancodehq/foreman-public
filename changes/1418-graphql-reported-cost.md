# fix(github): record reported GraphQL query costs

## What changed

Automated GraphQL query reads obtain GitHub's reported cost at the transport boundary and use it for budget spend. Pending budget records carry an optional reported cost while retaining their conservative cost for admission and older readers. Unsupported queries, response errors and missing or invalid costs keep the reserved bound.

## Why

Conservative GraphQL reservations overstated actual usage in status and capacity reports. Measuring each response makes recorded spend reflect GitHub's charge without changing admission.

## Decisions

Inject and strip an aliased rateLimit selection centrally so callers, cache keys and response shapes remain unchanged. Preserve ledger version 1 and reservation settlement. The coordinator compares live usage after release; this lane uses synthetic responses only.
