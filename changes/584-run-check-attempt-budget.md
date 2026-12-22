# feat(checks): enforce the post-merge attempt budget

## What changed

Retain each check attempt and report its result class, budget and next step. Refuse attempts beyond three for the same issue, commit, check and recipe tree. Keep status projected to the latest attempt and publication tied to an exact attempt.

## Why

The coordinator can recover its next action from the ledger without counting reruns in its context.

## Decisions

Older Foreman releases cannot read a ledger after it contains multiple check rows for one issue. Downgrade after a second attempt is unsupported and fails every ledger-backed command with `invalid check record`; retain this release and fix forward. No automatic ledger downgrade is provided.

Keep issue-wide attempt numbers and existing publication markers. Compare recipe directory trees so unrelated merges do not reset the budget; changed recipes get a fresh budget.
