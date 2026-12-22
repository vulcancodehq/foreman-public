# fix(cli): make foreman exec signal-safe, heartbeat-enforcing, and output-capped

## What changed

- Extracted `foreman exec` from `crates/foreman-cli/src/main.rs` into `crates/foreman-cli/src/exec.rs`.
- Added an async-signal-safe `ExecSignalGuard` backed by a process-lifetime `std::io::pipe()` self-pipe and process-global guard mutex, installing `SIGTERM`, `SIGINT`, and `SIGCHLD` handlers (`SA_RESTART`) without closing the pipe FD across signal invocations.
- Isolated the child command in its own process group (`CommandExt::process_group(0)`) while keeping `Stdio::inherit()` in human mode, forwarding `SIGTERM`/`SIGINT` to `-child_pgid`, holding the direct child unreaped via `waitid(WEXITED | WNOWAIT | WNOHANG)` while checking for surviving PGID members, and escalating to `SIGKILL` on `-child_pgid` after a short grace period before reaping.
- Enforced terminal `slot.heartbeat` errors (`forbidden`, `not_found`) by scrubbing the capability token, setting revocation state, waking the wait loop immediately, and terminating `-child_pgid`; fixed `Condvar::wait_timeout` spurious wakeups with explicit deadlines; made `SlotLeaseGuard::release_now()` idempotent and non-blocking by sending `slot.release` before a bounded heartbeat-thread join.
- Capped `--json` stdout and stderr capture to a 1 MiB tail ring per stream while draining pipes to EOF, trimming up to 3 leading UTF-8 continuation bytes on truncation, emitting `stdout_truncated` and `stderr_truncated`, and releasing the slot lease and restoring signal dispositions before joining capture threads.
- Updated `docs/commands.md#foreman-exec` and added unit and out-of-process integration tests in `crates/foreman-cli/src/exec.rs` and `crates/foreman-cli/tests/integration/exec_cli.rs`.

## Why

Previously, `foreman exec` neither forwarded `SIGTERM`/`SIGINT` to its child process group nor reacted to revoked/expired slot leases during execution, could block `slot.release` behind a hung heartbeat RPC or inherited pipe EOF, and buffered unbounded `--json` output in memory.

## Decisions

- Kept `ExecSignalGuard`'s wake pipe open for process lifetime in a `OnceLock` so an in-flight signal handler can never write to a closed or reused FD.
- Held the exited child leader unreaped with `waitid(..., WEXITED | WNOWAIT | WNOHANG)` while probing non-leader PGID members so `SIGKILL` on `-child_pgid` cannot suffer a PGID reuse race and well-behaved children without grandchildren exit without waiting for the grace timeout.
