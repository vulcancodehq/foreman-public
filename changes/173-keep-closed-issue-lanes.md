# fix(planner): keep a running lane's slot after its issue closes

## What changed

Plan, status, and launch count a ledger lane marked running after its issue closes. Plan attaches a matching open PR and its files to the running row. The explicit `--running` flag still accepts only open issues.

## Why

The lane may still be finishing in its checkout after its PR merges. Its slot remains occupied until the ledger records its exit.

## Decisions

Without an open PR, a closed issue's running lane holds a slot with an empty path and resource footprint.
