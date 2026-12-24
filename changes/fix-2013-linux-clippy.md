# fix(observability): fix Linux clippy, host-independent log_dir test, and SIGINT follow handling

## What changed

- `foreman logs` identifies an open log file by the platform's own device and inode types instead of converting the device ID to `u64`.
- `foreman logs … --follow` exits with status 0 on `SIGINT` even when it was started with `SIGINT` ignored.
- The lane log retention test runs as the current user and no longer needs the `foreman-lane` OS user.

## Why

- The device ID is `i32` on macOS and already `u64` on Linux, so the conversion failed Clippy's `useless_conversion` lint in the `rust-linux` job.
- A non-interactive shell starts background jobs with `SIGINT` ignored. macOS drops an ignored signal before `sigwait` sees it, so a follow started that way could not be interrupted.
- CI runners have no `foreman-lane` user, so the test failed there.

## Decisions

- Use `libc::dev_t` and `libc::ino_t`, as the trusted directory checks in `foreman-ipc` do. This needs no conversion, lint suppression, platform branch or second `fstat`.
- Restore the default `SIGINT` action after blocking the signal, so an interrupt stays pending for `sigwait` and cannot end the process in between. No signal handler is needed.
