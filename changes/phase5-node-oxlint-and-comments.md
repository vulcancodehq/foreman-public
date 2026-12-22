# refactor(tooling): burn down Oxlint debt and clean script and test comments

## What changed

Lower the Node tooling warning budget after refactoring distribution and release tooling and their tests. Remove obsolete comments and document how Pair schedules split reviewers when concurrency slots are limited.

## Why

Explicit inputs and named helpers lower the warning budget and make release behavior easier to trace.
