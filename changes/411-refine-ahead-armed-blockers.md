# feat(planner): refine ahead of armed blockers

## What changed

Plans expose bounded `refine_ahead_candidates` for blocked draft or stale agent issues whose local blockers have armed closing PRs. The coordinator consumes these after ordinary refinable work, and human plans show their blockers.

## Why

Drafting while a blocker finishes lets an issue become ready as soon as the blocker merges when the merge leaves its footprint fresh. Refine-ahead candidates stay blocked and use only remaining refinement lookahead.

## Decisions

Keep derived states, admission and freshness rules unchanged. Add an additive JSON field and informative contract guidance without changing lint or contract version 2.
