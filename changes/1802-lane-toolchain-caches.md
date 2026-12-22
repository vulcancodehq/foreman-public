# feat(lanes): provision Seatbelt-allowlisted per-account toolchain caches and Rust PATH

## What changed

Lanes can provision and reuse per-account Rust, Go and pnpm caches under `caches_root`. Launch and resume add the account's cache to the Seatbelt write-fence and expose the cache environment and Rust tools to builds. `foreman doctor` checks the configured cache permissions, ownership and paths.

## Why

Persistent caches avoid downloading toolchains and dependencies into each fresh workspace. Managed lane binaries keep precedence on `PATH`.

## Decisions

Host setup creates separate cache roots for the primary and routed accounts. The existing lane launcher creates the private toolchain directories as the lane user.
