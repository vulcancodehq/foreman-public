# fix(verify): bound queries and probes by actionable lanes

## What changed

Verification limits GitHub queries to actionable lanes and remaining local branches, batches result-named PR and head lookups, reuses local Git listings, and probes each checkout boundary once per run. Requested PR verification limits ledger evidence to its matching lane.

## Why

Repeated verification previously queried every historical result and repeatedly inspected local branches and execution boundaries, making idle verification grow with ledger history.

## Decisions

Keep failed and abandoned lanes actionable. Preserve historical branch cleanup through merged head lookups attributed by closing issues, branch issue numbers, then plain local result-file reads; only actionable result-named PRs are sent to GitHub. Cache successful and failed boundary probes only within one run. Keep persisted records and verification output unchanged.
