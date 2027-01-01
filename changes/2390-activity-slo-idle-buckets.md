# feat(activity): split zero-active eligible time into two buckets

## What changed

`foreman activity --slo` reports `ready_unlaunched_minutes` and `awaiting_refinement_minutes`, which add up to `zero_active_eligible_minutes`. Human output shows them on one line. Both are absent unless the admission log was read. Existing values do not change.

## Why

One idle total could not tell a slow launch of ready work from a wait for refinement.

## Decisions

- Time is ready while any session of the repository has an unlaunched admitted issue, so that bucket wins when overlapping sessions disagree.
- The split uses the existing admission records, so older logs work.
