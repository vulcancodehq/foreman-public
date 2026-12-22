# fix(testing): select inventory tests for their checked inputs

## What changed

`pnpm test:changed` selects the coordinator enforcer inventory for `test/` and `src/commands/` changes, the skill inventory for refine prompt changes, and the lane principles, distribution and release inventories for Pair changes.

## Why

Those inputs could change without running the inventory checks that read them, allowing lane checks to pass before main failed.

## Decisions

Keep prefix matching and return each selected inventory test once in table order.
