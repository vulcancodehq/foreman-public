# fix(lanes): resolve the outcome of a lane that exits before startup

## What changed

When a lane's process exits before its startup marker, launch, resume and notify now record the outcome watch would give it, using the PRs they read before spawning. Reconcile then raises its ruling for the lane.

## Why

The lane kept outcome `running` after it had ended, and watch only resolves running lanes, so the failure went unnoticed.
