# feat(lanes): fix in-scope own-PR check failures and yield held lanes to prerequisites

## What changed

Shared lane and Pair principles classify own-PR failures by causal evidence. The coordinator can rule in scope, authorize a clarification, or hold a stopped lane on a separate prerequisite. Native blockers release stopped-lane and held-PR occupancy until closure, without releasing live processes or allocations. Synthetic scenarios and admission tests cover the policy and yield boundary.

## Why

Caused regressions need repair in the same PR. Unrelated prerequisites need a coordinator-owned transition that frees capacity instead of deadlocking behind the blocked PR.

## Decisions

Yield derives from visible open native blockers and the existing ledger, including across restart. Incomplete evidence without a visible blocker retains occupancy. No contract, result format or Pair review algorithm changes.
