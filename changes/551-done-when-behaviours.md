# docs(contract): name behaviours in Done when, not tests

## What changed

Contract §6.1 and issue-authoring guidance make Done when describe observable behaviours, with critical paths when the consuming repository defines them. Implementers choose the tests. Fixes reproduce the reported failure on old code, and Choices made records design, interfaces and behaviour rather than test-case lists.

## Why

Prescribing test files, cases, counts, fixtures and undocumented message wording in issues couples tests to implementation details and creates unnecessary test volume.
