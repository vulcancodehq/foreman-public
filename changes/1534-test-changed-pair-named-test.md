# fix(testing): select named Pair tests for changed bin modules

## What changed

`pnpm test:changed` selects the existing `packages/pair/test/pair-<name>.test.mjs` for each changed direct `packages/pair/bin/<name>.mjs` module, including deleted or renamed-away paths. These candidates join the same set as inventory checks and support importers, so each selected test runs once.

## Why

Pair runtime changes could pass branch checks without running their named regression tests, leaving failures to surface on main.

## Decisions

Keep the mapping pure and leave missing-test filtering and deduplication in the existing command pipeline. Preserve the Foreman named-test rule and support-importer selection.
