# fix(visual): stop review-only retries of acceptance-only holds

## What changed

Watch retains the Pair check state for each launched PR head. Finished acceptance-only holds ignore review-only fingerprint changes and retry on a new head or Pair check transition, preserving existing transient retries and limits.

## Why

Repeated deterministic holds consumed QA slots without changing the result.

## Decisions

Keep the baseline in memory and establish it without launching after a watch restart. Ledger and fingerprint formats stay unchanged; policy, helper and grant changes take effect through the existing triggers.
