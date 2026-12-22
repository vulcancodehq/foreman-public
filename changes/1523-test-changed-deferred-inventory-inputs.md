# fix(testing): select deferred inventory checks for changed inputs

## What changed

`pnpm test:changed` selects Pair's persisted-field test for `packages/pair/bin/` changes, the skill inventory for `src/commands/` changes, and the coordinator enforcer inventory for `src/lint/rules.ts` changes.

## Why

Branches could pass their selected tests while omitting inventories that check the changed inputs, allowing failures to reach main.

## Decisions

Keep the existing prefix table, selection order and deduplication. Broader inventory input declarations remain in #1527.
