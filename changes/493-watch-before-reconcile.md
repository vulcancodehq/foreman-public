# fix(coordinator): start the watch before reconciliation

## What changed

Initial startup issues status, plan, lanes and authority reads in parallel, then checks readiness under `--afk`. Reconciliation waits until the watch starts. Verify and other long commands run in the background, with the dry-run result checked before live verify.

## Why

Sequential startup reads and a verify timeout delayed the pilot watch and first launch. Starting the watch before reconciliation keeps lane events visible while long commands complete.
