# fix(watch): recover startup reads and enforce one watch per repository

## What changed

Watch retries transient startup snapshot and release reads, classifies startup exits, quarantines corrupt baselines, and enforces a repository lock using the ledger's stale-owner rule. Successful polls save a separate heartbeat, shown with the watch pid in status. Unknown release reads continue retrying without requiring another default-branch commit.

## Why

Network blips, damaged baselines and overlapping starts could stop or duplicate supervision while the founder was away.
