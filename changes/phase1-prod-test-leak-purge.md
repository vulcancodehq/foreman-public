# refactor(crates)!: remove test-only APIs from production builds

## What changed

Gate the diagnostic config factory, broker fakes and lifecycle bypass behind `test-support`. Keep control-plane App config and secrets on the broker's primary types. Remove unused token issuance, slot acquisition and workspace reclamation code, and move buffer address and pixel inspection into their tests. Foremand now rejects the retired YAML keys `pending_revocations_path`, `pr_files_path` and `main_health_path`.

## Why

The test suites and local benchmark can opt in to helpers while shipped binaries keep their production dependency trees free of `test-support`. SQLite already stores the state associated with the retired YAML keys.

## Decisions

Run the benchmark with `cargo run --locked --release -p foreman-bench --features soak`. The strict Clippy budget checks `foreman-bench` with `soak` in its own invocation.
