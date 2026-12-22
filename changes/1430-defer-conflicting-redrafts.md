# feat(planner): defer redrafts whose lane conflicts with a running lane

## What changed

`plan.refinement.candidates` leaves out a refinable row whose existing valid lane conflicts with a running lane, its open PR files or an unlinked open PR footprint. The row stays in the `refinable` queue, in its waiting group. Each plan recomputes the conflict, so the row is offered again once the running lane releases its footprint.

## Why

A stale spec redrafted while a conflicting lane runs goes stale again when that lane merges, so the draft is wasted and apply rejects it.

## Decisions

- The filter reuses the planner's existing running-lane conflict check, the same one that orders the `refinable` queue, and stores no deferral.
- Rows without a valid lane, `refine_ahead_candidates`, `refinement.count` and explicit single-issue refinement are unchanged.
