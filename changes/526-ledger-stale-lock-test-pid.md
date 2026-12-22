# fix(lanes): make the stale ledger lock test independent of host pids

## What changed

The stale ledger lock test uses the pid of an exited child and asserts that probing it returns ESRCH before planting the lock. Reclaim, live-owner and unknown-owner assertions remain intact.

## Why

The fixed pid 1234 could belong to a live or unreadable process on CI, causing the test to time out instead of reclaiming the stale lock. Production lock behavior is unchanged.
