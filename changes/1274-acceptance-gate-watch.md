# feat(watch): run delegated gates for approved acceptance heads

## What changed

Watch runs the shared visual gate for enrolled unarmed acceptance-only heads after Pair succeeds. Covered designs record their decision, arm the exact head and publish Visual QA. Held gates emit `acceptance-gate-held` once per head; transient contention retries up to five polls.

## Why

Approved design PRs can progress under existing grants without waiting for the coordinator to notice. Uncovered or refused approvals identify the founder step still owed.
