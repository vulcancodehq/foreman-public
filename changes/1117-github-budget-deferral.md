# feat(budget): defer background work before GitHub budgets run out

## What changed

Watch postpones eligible Visual QA, PR-check and snapshot launches until the shared credential budget resets, using the optional `budget.github_defer_percent` threshold (default 20). Deferred snapshots remain pending through quiet polls and retain the last snapshot-derived state until refreshed. Queued processing continues to receive fresh snapshots. Deferrals log once without spending attempts or interrupting children.

`decide` refuses before its first write when recorded operator or Foreman App core budgets cannot cover its remaining body and verification steps, including gate-only retries. Unknown or unreadable budgets permit work.

## Why

Preserve GitHub capacity for founder commands and avoid predictable partial decision writes when a credential is nearly exhausted.

## Decisions

Keep deferral at watch launch points and preserve QA cooldowns. Use stderr diagnostics without changing ledger or event formats. Retain the contract version because the configuration key is optional. The decision guard uses recorded header-bearing operations only and does not reserve capacity.
