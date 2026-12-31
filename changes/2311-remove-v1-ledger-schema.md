# refactor(contract): remove dead v1 ledger schema and stale docs

## What changed

Removed the seven unreferenced JSON-ledger definitions from `command-results.schema.json` and the custom `timestamp` format validator that only they used. The contract and docs no longer mention `lane.json`, `foreman migrate`, `project-sync --config`, the `@vulcancodehq/foreman` package, the JavaScript `decisions()` API or the retired eval harness.

## Why

Visual QA runs live in SQLite, so the JSON-ledger schema and its timestamp parser had no callers. The stale prose described behaviour that v2 does not have.

## Decisions

Output format stays at version 2: the removed definitions described local v1 storage, never CLI output.
