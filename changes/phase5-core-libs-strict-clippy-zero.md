# refactor(crates): eliminate strict clippy debt across shared libraries

## What changed

Lowered the strict Clippy budget by 134 warnings across nine shared crates.
Five crates reached zero on macOS and Linux, and the macOS budget delta is empty.

## Why

Strict checks now catch regressions against lower library budgets on both platforms.

## Decisions

Phase 5.5b will migrate the 12 APIs that still trigger strict warnings together with their workspace callers.
