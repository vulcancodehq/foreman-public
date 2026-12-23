# fix(ipc): serialize macOS test socket binds against child spawns

## What changed

Added a `#[cfg(test)]` `RwLock` guard in `foreman-ipc` so unit tests that create Unix listening sockets (`UnixListener::bind`, `unix_stream_socket`) hold a shared read lock while macOS unit tests spawning child processes (`/bin/chmod`, `/bin/ls`, `/usr/bin/sandbox-exec`) hold an exclusive write lock across `.spawn()`. Updated the covered helper source digests (`foreman-roles-helper`, `foreman-rundir-helper`).

## Why

macOS XNU lacks `SOCK_CLOEXEC`, so socket creation and `fcntl(FD_CLOEXEC)` are two syscalls. Concurrent test process spawns could inherit a listening Unix socket FD during that window and keep the socket accepting connections after `drop(listener)`, causing `privilege::rundir::tests::flat_socket_removal_*` to flake in macOS CI.

## Decisions

Scoped the lock strictly to `#[cfg(test)]` and released the write lock immediately after `.spawn()` (before waiting on the child) so production code paths are unchanged and tests remain fast and deterministic without sleeps or retries.
