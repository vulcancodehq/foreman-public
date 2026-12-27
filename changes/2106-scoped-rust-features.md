# fix(ci): preserve workspace-unified Cargo features in scoped Rust pre-push tests

## What changed

- Updated `scripts/rust-test-selection.ts` to read non-default workspace-unified features from `cargo metadata --locked --format-version=1` (`resolve.nodes[].features`, excluding `"default"`) and emit `--features <pkg>/<feat>,...` on scoped package and integration-test `cargo test` commands.
- Moved CLI-only `cargo metadata` shape validation (`isCargoMetadata`) into `scripts/test-rust-changed.ts` so `scripts/rust-test-selection.ts` stays within the 400-line Oxlint limit with zero warnings.
- Extended `test/rust-test-selection.test.ts` to verify workspace-unified feature preservation across package-scoped, target-scoped, module-filtered, and deleted-test selections.

## Why

Under `cargo test --locked --workspace`, Cargo unifies non-default features across workspace members (including `foreman-ipc/async-server`, `foreman-protocol/async-io`, `foreman-runtime/async-runtime`, `foremand/test-support`, and `foreman-bench/soak`). Running scoped `cargo test -p <pkg>` without those features silently skipped feature-gated tests such as the 9 `#[cfg(feature = "async-server")]` tests in `crates/foreman-ipc/tests/ipc_integration.rs`.

## Decisions

- Derive enabled non-default features directly from `cargo metadata`'s workspace resolve graph instead of hardcoding per-crate feature flags so new workspace-unified features are picked up automatically.
