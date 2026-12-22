# feat(journal): record lane end times and report occupancy

## What changed

Record optional lane end times, clear them on reruns, and append successful refinement writes to a private local refine log. Add a read-only journal occupancy report for concurrency, completed durations, idle gaps, refinements and slot-limit plans.

## Why

Make throughput constraints visible from local Foreman records without reading coordinator transcripts or GitHub history. Preserve ledger v1 and existing journal comparison compatibility.
