# fix(launch): load the snapshot before taking the ledger lock

## What changed

Live launch loads its full snapshot before taking the ledger lock. Planning, admission and attempt-budget rechecks still use the locked ledger, including running lanes and reviewed queued records that change during the load.

## Why

A slow snapshot load held the ledger lock long enough for concurrent ledger writers to time out. Loading it first keeps the ledger available during that read.
