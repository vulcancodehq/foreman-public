# fix(queue): load the snapshot before taking the ledger lock

## What changed

Live `launch --after` loads its snapshot and checks goal scope before taking the ledger lock. Running lanes, attempt budgets and queued-record replacement still use the locked ledger.

## Why

Slow snapshot reads held the lock long enough for other ledger writers to time out.

## Decisions

Preserve refusal order and all exported interfaces. Queue records remain previews; execution rechecks admission after the blocker merges. Delegated goal issue reads in the locked attempt-budget check remain unchanged.
