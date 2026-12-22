# feat(coordinator): preserve delegated recovery decisions and replacement budgets

## What changed

Recovery replacements share a durable three-attempt ledger lineage. Launch checks native relations, resume checks the lineage budget, and lanes reports it. Coordinator guidance checks recovery grants, answers delegated questions on new evidence, and preserves founder gates. A synthetic scenario covers grants, restart and exhaustion.

## Why

Authorized recovery must advance across restarts without discarding unrelated questions or resetting attempts by filing another issue.
