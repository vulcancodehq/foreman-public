# feat(status): derive repository status on demand

## What changed

Added a read-only status command showing running lanes, ready and refinable counts, the founder queue, pause state, and current PR and main CI alerts. Shared PR alert thresholds with watch.

## Why

The founder can inspect Foreman's current state without storing a second copy in the control issue or local state.

## Decisions

Status takes its running order, counts, and pause state from the planner, and uses the snapshot timestamp for alert ages.
