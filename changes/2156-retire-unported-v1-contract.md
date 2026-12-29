# refactor(contract): retire unported v1 features under contract 2

## What changed

The contract now marks version 1 behaviour that was never ported as retired: the `lanes-payload`, `Status` and `Handover` results, `Plan.visual`, the command error `deferred` property, usage-limit continuation, the `run-diagnostic` registry and live `visualEvidence` hydration.

`implementer.fallbacks[].min_credits_usd`, `budget.github_defer_percent` and `visual_qa.incremental_rounds` are deprecated. Files that contain them still pass lint, and Foreman ignores them. `foreman config --explain` no longer reports `budget.github_defer_percent`.

A test now compiles every embedded contract schema, replacing a loop that discarded its results.

## Why

The contract described behaviour that Foreman does not have, which blocked pruning the obsolete command result schemas.

## Decisions

The contract stays at version 2. The retired command result definitions stay in their schemas until the output format version changes.
