# fix(ledger): attempt acquisition after reclaiming a stale lock

## What changed

Lock acquisition immediately attempts an exclusive open after reclaiming a provably dead stale owner, even when reclamation consumed the waiting budget. The reclaim guard is released before that attempt; live and unknown owners still time out as before.

## Why

Filesystem work under shared-suite load could exhaust the watch lock's acquisition budget, causing a timeout after the stale lock had already been removed. A zero-budget regression case now reproduces that boundary deterministically without increasing deadlines or retrying checks.
