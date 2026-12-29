# refactor(contract): bump command results to output format 2

## What changed

`contract/schema/command-results.schema.json` is now `urn:foreman:output:2:command-results`. It drops 179 definitions that no live command uses, including `lanes-payload`, `Status`, `Handover` and `VisualPlan`, and the optional `visual` property on plans.

The performance decision and the public part of a measure observation are now references to their own schemas instead of inline copies. A test compiles every remaining command result definition offline.

## Why

The version 1 features these definitions described were retired in #2156. Removing them makes the schema match what Foreman emits.

## Decisions

`command-error` stays at output format 1. Definitions still referenced by live commands stay until those commands are aligned.
