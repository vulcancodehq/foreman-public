# fix(reconcile): stop repeating completed PR verification

## What changed

Record clean full merged-PR verification in the local ledger and suppress repeat reconcile actions. Incomplete verification remains eligible for retry. Keep the newest 100 completion records and accept older ledgers without the optional array. Completion records stay internal and are omitted from `lanes --json` to preserve its published schema.

## Why

Recent merged PRs kept generating verify actions after verification had completed, consuming coordinator work without new results.
