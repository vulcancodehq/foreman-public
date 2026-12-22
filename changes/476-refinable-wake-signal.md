# refactor(watch): wake refinement from the plan signal alone

## What changed

Watch uses persisted plan refinement and released-lane occupancy as the sole
condition for `refinable-changed`. Idle release wakes only actionable refinement;
paused, zero-capacity and unchanged candidate signals do not wake it.

## Why

One predicate replaces overlapping refinable-state and release triggers while
preserving actionable hold and last-stopped-lane wake scenarios.
