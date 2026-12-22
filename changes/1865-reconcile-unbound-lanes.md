# fix(lanes): reconcile unbound lanes on closed issues

## What changed

`foreman verify` now matches unbound lanes on closed issues to recent linked merges and retires stale exited lanes once their linked PRs are closed. Foreman records the PR it observes at lane exit and can bind a newly opened or linked PR to the latest exited attempt.

## Why

An unbound exited lane could keep a closed goal pending verification after a manual merge or issue closure.
