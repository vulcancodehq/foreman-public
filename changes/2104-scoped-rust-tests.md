# feat(ci): scope pre-push Rust tests to impacted crates and changed targets

## What changed

- Added `scripts/rust-test-selection.ts` and `scripts/test-rust-changed.ts` (`pnpm test:rust:changed [<base>] [--dry-run]`), computing affected Rust crates via `cargo metadata --locked --format-version=1` reverse-dependency closure and narrowing leaf integration test-only edits to their affected test targets/modules while failing closed to `--workspace` on workspace manifests, toolchain pins, shared fixtures, or unmapped `crates/` paths.
- Wired `scripts/test-rust-changed.ts` and `scripts/rust-test-selection.ts` into `scripts/test-selection.ts` inventory triggers and added table-driven unit tests in `test/rust-test-selection.test.ts`.
- Updated `AGENTS.md`, `docs/development.md`, and `docs/testing.md` so Rust pre-push checks keep workspace-wide static checks (`cargo metadata`, `cargo fmt --check`, `cargo clippy --workspace --all-targets`, `check-rust-invariants.ts`) on every push while using `pnpm test:rust:changed` (with `<last pushed head>` on review fixes) and keeping `main` CI's full `cargo test --locked --workspace` unchanged.

## Why

Running `cargo test --locked --workspace` across all 26 crates on every incremental review-fix push adds 2+ minutes of build-slot contention even for leaf test-only edits, whereas Node checks already scope pre-push tests with `pnpm test:changed` and rely on `main` CI for full-suite gating.

## Decisions

- Keep workspace-wide `pnpm verify:formal:drift`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `node scripts/check-rust-invariants.ts` on every Rust push so cross-crate compilation, formal drift, and invariant regressions are still caught locally before push.
- Narrow directory-rooted integration test modules (`tests/<target>/<mod>.rs`) only when `mod <mod>;` is declared in the target root, the file is a non-deleted `.rs` file, and neither the target root nor any sibling references `<mod>` or uses a wildcard `super::*`/`crate::*` import; otherwise fail closed to the full integration test target or package.
