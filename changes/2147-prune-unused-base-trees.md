# fix(git): prune unused base trees without racing their readers

## What changed

`foreman-reviewerd` and `foreman-diagd` now keep the newest three base trees per repository. They prune at startup and then every minute. Pruning in all daemons also removes staging entries and digest records that an interrupted build or removal left.

A base tree that a launch, a Pair config read, a review or a diagnostic job uses is pinned, and pruning never removes it. Visual refinement locks the tree that it reads, so its deletion waits.

## Why

Every reviewed head and diagnosed commit left a full checkout under `bases/`, which grew until someone deleted it by hand. `foremand` already pruned after a pre-warm, but it could remove a tree between its build and its clone.

## Decisions

- Pins live in the daemon's memory, because each daemon has its own bases root.
- A cancelled provision keeps its pin until the clone that it queued has finished.
- Maintenance renames what it removes to `.retired-<uuid>`, which a launch never deletes.
- A failed or contended removal is logged and tried again at the next maintenance point. It fails no launch, review or startup.
