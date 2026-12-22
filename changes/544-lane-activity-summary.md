# feat(journal): summarise local lane activity across repositories

## What changed

Added read-only `foreman activity --since` with repeatable `--repo` selection and human or JSON output. Reports lane outcomes, retries, causes, attempt durations, notices, disagreements, refinements, slot-limit holds and evidence paths per repository and in total.

## Why

Workflow reviews need a single local activity summary and an inventory of evidence paths across repositories.

## Decisions

Share attempt and plan/refine counting with journal occupancy. Mark ledger fallbacks and pool raw duration samples for total percentiles. List evidence paths without reading contents or calling GitHub.
