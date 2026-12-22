# fix(ipc,tests): release IPC permits before close, add proc test helpers, and remove flaky test races

## What changed

- `foreman-ipc`: `handle_connection` now wraps connection permits and the underlying socket/connection inside a `GuardedConn<T>` whose declaration-order drop releases per-UID and global permits strictly before closing the socket file descriptor on every return, error, panic, or task-cancellation path.
- `foreman-test-support`: added `proc` (`ChildGuard`, `FifoRendezvous`, `CliRunner`, `wait_for_condition`, `wait_until_async`) with zero strict Clippy warnings and replaced duplicate `ChildGuard`, `mkfifo`, and `FifoUnblocker` test helpers across the workspace.
- Determinized three flaky CI tests (`events_stream_handles_stdout_broken_pipe_cleanly_without_panic`, `dual_socket_channel_peer_isolation_and_lane_saturation_cannot_starve_founder`, and `events_subscribe_replays_streams_live_recovers_lag_and_releases_permit_on_eof`).
- Added clock injection to `InMemoryBrokerClient` and pinned `InProcessForemand` to a deterministic fixed clock, replacing duplicate test clocks, wall-clock `Utc::now()` / `SystemTime::now()` calls, cap-file `sleep(10ms)` loops, and unbounded `yield_now()` spins across integration tests.

## Why

Dropping `RpcConnection` before semaphore permits allowed peers observing server-side EOF to reconnect immediately and get rejected under tight connection caps. Combined with macOS pipe read-FD inheritance across parallel test threads, fixed-count broken-pipe mocks, and wall-clock/busy-spin test synchronization, this produced intermittent CI flakes and redundant test boilerplate.

## Decisions

`FifoRendezvous` opens named FIFOs with `O_RDWR | O_NONBLOCK | O_CLOEXEC` and waits via `poll(2)` so child writers never deadlock on `open()` and parent readers time out cleanly if a child exits early. `InProcessForemand` pins both `ForemandBuilder` and `InMemoryBrokerClient` to the same fixed epoch (`1_800_000_000`) so capability expiry and issue timestamps never depend on host wall-clock time.
