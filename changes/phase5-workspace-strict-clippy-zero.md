# refactor(rust): enforce zero strict clippy debt workspace-wide

## What changed

The Rust workspace enforces a five-argument Clippy limit and a zero budget for strict warnings, suppression attributes, and fossil comments. The coordinator enforcer inventory points to the receipt refusal test for `issue-write --append-decision`.

## Why

Zero budgets catch strict Clippy and source regressions in every crate. UTC-only Chrono features remove the macOS CoreFoundation dependency from `foreman` and `foreman-roles-helper`.

## Decisions

Planner, GitHub pagination, and store APIs take typed requests. The design result uses a Rust eligibility enum that serializes as the existing `eligible` JSON boolean.
