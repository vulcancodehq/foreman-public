# refactor(cli,runtime): expose CLI lib seams and un-gate POSIX username validation

## What changed

- Extracted `MAX_POSIX_USERNAME_LEN` and `validate_posix_username` from `crates/foreman-runtime/src/runtime.rs` into a new ungated `crates/foreman-runtime/src/username.rs` module, re-exported unconditionally from `foreman_runtime` (and kept re-exported from `foreman_runtime::runtime`).
- Added standalone `cargo check --locked -p foreman-cli` to `featureGateChecks` in `scripts/check-rust-invariants.ts`.
- Moved `crates/foreman-cli/src/main.rs` and `crates/pair-cli/src/main.rs` to `src/lib.rs`, exposing `run()` and `run_from(...)` library entrypoints behind thin `src/bin/foreman.rs` and `src/bin/pair.rs` binary shims while keeping `foreman-roles-helper` untouched and preserving zero-Tokio normal dependency trees.
- Updated Node CLI source inventory helpers (`test/support/rust-cli-tree.ts`, `test/support/rust-inventory.ts`) and `test/hosts/verify-hosts/features/enable.md` to reference `src/lib.rs`.

## Why

Standalone `cargo check --locked -p foreman-cli` previously failed without workspace feature unification because `foreman_runtime::validate_posix_username` was gated behind `async-runtime`. Exposing `lib.rs` entrypoints on `foreman-cli` and `pair-cli` also provides clean in-process library seams without double-compiling CLI modules across library and binary targets.
