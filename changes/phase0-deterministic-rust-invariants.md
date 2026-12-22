# fix(ci): set CARGO_INCREMENTAL=0 in check-rust-invariants and sync budget

## What changed

- Passed `CARGO_INCREMENTAL=0` to the strict `cargo clippy` invocation inside `scripts/check-rust-invariants.ts` so local macOS runs match GitHub Actions (`dtolnay/rust-toolchain` sets `CARGO_INCREMENTAL=0`), avoiding rustc incremental duplicate-diagnostic skew (such as `crates/pair-cli/src/reviewer_ops.rs:94` emitting `clippy::unwrap_used` twice under incremental builds and once with `CARGO_INCREMENTAL=0`).
- Lowered `scripts/rust-lint-budget.json` to match the deterministic `CARGO_INCREMENTAL=0` counts (`pair-cli` 13 -> 12).

## Why

After merging `#1708`, the macOS `rust` CI job failed on `node scripts/check-rust-invariants.ts` with `pair-cli` under budget while local runs with default incremental compilation reported 13 warnings.

## Decisions

- Disable incremental compilation only for the isolated `target/clippy-invariants` lint pass rather than globally so normal `cargo test` workflows keep fast incremental builds.
