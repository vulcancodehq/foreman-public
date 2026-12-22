# fix(run): persist scoped results on startup shutdown

## What changed

Scoped runs retain a fallback goal result before watch starts. Signal shutdown before the first brief now records the frozen targets and a stopped outcome, with unknown progress, null closure/verification fields and an explicit not-evaluated reason. Fresh brief evidence replaces the fallback as soon as it is available.

Both coordinator harnesses have deterministic synthetic coverage for an immediate watch-triggered startup abort and a shutdown after observing paused progress. The tests verify no coordinator starts and watch and lock cleanup complete.

Selected closed issues, from the initial snapshot or a supplementary selection read, are covered through result persistence and historical status JSON without a false open or completion claim.

## Why

An early abort could previously omit goal-result.json. The paused-shutdown regression also depended on a short timer racing startup filesystem work.

## Decisions

Keep watch ordering and existing exit statuses, completion, unresolved outcomes and safety supervision. The fallback records membership without new snapshot/ledger reads or claims of completion or verification.
