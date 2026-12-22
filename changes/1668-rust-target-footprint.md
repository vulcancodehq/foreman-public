# build(cargo): shrink dev and test target directories

## What changed

Dev and test builds of workspace crates keep only line tables, and third-party dependencies build without debug information. Panic backtraces still report files and lines. Each crate with several Rust integration test files now links them into one `tests/integration` executable, with each former file kept as a module. The workspace links 16 integration test executables instead of 49. On macOS, a fresh `cargo test --locked --workspace --no-run` target directory shrank from 8.7 GiB to 4.8 GiB: the profile change saved 2.1 GiB and the consolidation 1.6 GiB.

## Why

Every checkout and worktree held about 9 GiB of debug and test artifacts. Most of it was full debug information for every dependency and one statically linked executable per test file.

## Decisions

Run one former test file with `cargo test -p <crate> --test integration <suite>::`. The filter matches substrings, so `foreman-cli`'s `cli.rs` became `offline_cli.rs`: `cli::` also selected every `*_cli` suite. Crates that had a single integration test file keep it unchanged. `profile.test` inherits the `profile.dev` settings, so it has no section of its own. The suites now share a process; none of them changes environment variables, the current directory, the umask or other process-wide state.
