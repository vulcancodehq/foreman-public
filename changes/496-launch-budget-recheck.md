# perf(lanes): reuse the launch snapshot for budget rechecks

## What changed

Live launch loads one full snapshot and reuses it for the locked pre-spawn attempt-budget recheck. When that budget consults retry rulings, launch refreshes only the launched issue's body without mutating the admitting snapshot.

## Why

A second full snapshot read delayed every live launch while holding the ledger lock. Refreshing the relevant issue retains the retry-ruling recheck while avoiding that repeated load.

## Decisions

Launch and attempt-budget evaluation share one predicate for consulting rulings. Missing or mismatched issue reads retain the snapshot body; thrown read errors propagate before reservation. The authority store is still read fresh, while goal hierarchy data intentionally comes from the admitting snapshot.
