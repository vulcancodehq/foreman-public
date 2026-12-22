# chore(rust): add clippy ratchet, CI invariant gates, and Cargo dep hygiene

## What changed

- Added `clippy.toml` (`cognitive-complexity-threshold = 15`, `too-many-lines-threshold = 80`) and `scripts/check-rust-invariants.ts` (`pnpm check:rust-invariants` / `pnpm lint:rust-budget`) wired into both `rust` and `rust-linux` CI jobs in `.github/workflows/ci.yml`.
- Enforced zero-Tokio normal dependency trees (`foreman-cli`, `pair-cli`, `foreman-contract`, `foreman-ipc --no-default-features`), banned TLS/crypto crates across `--target=all` (`aws-lc*`, `rsa`, `rustls-platform-verifier`, `reqwest v0.13`, `openssl*`), `--no-default-features` and standalone builds (`foreman-protocol`, `foreman-ipc`, `foreman-runtime`, `pair-cli`, `foreman-contract`), and an unbypassable `--force-warn` Clippy + `#[allow/expect(clippy::too_many_arguments)]` ratchet in `scripts/rust-lint-budget.json` using an isolated `target/clippy-invariants` build directory.
- Enabled `clippy::todo = "warn"`, `clippy::unimplemented = "warn"`, `cargo::unused_workspace_dependencies = "deny"`, and `cargo::unused_dependencies = "deny"` in root `Cargo.toml`.
- Switched workspace `tokio` to `default-features = false` with explicit minimal features per member crate, removed dead/misplaced direct dependencies (`bytes`, `http`, `libc`, `chrono`, `nix`, `foreman-protocol`), and gated `secrecy`, `serde_json`, `serde_yaml_ng`, and cross-platform `uuid` behind `foreman-runtime`'s `async-runtime` feature (retaining macOS `uuid` for Seatbelt).
- Codified the refactor PR discipline and Rust invariant gates in `AGENTS.md` and `docs/development.md`.

## Why

Establish unbypassable Rust lint, feature-gate, and Cargo dependency invariants before refactoring the Rust workspace so regressions fail immediately in CI while existing technical debt ratchets monotonically down.

## Decisions

- Kept `too-many-arguments-threshold = 5` out of root `clippy.toml` and wrote the strict config deterministically into `target/clippy-invariants/clippy-conf/clippy.toml` with `--target-dir target/clippy-invariants`, avoiding both breaking `clippy::all` today and thrashing `target/debug` / `Swatinem/rust-cache`.
- Structured `scripts/rust-lint-budget.json` as `{ allowTooManyArgs, shared, platformDelta }` so both macOS and Linux fail closed on any regression while accounting for verified `#[cfg(target_os = ...)]` deltas (`darwin`: `foreman-runtime +5`; `linux`: `foreman-git +1`, `foreman-ipc +2`).
