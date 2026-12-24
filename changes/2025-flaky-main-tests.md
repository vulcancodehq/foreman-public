# fix(tests): remove four live sources of flakiness on main

## What changed

- The `foreman-ipc` unit tests that assert a dropped listener refuses connections hold the test spawn guard from before they bind until they finish. Production `unix_stream_socket` no longer takes a test-only lock.
- Before a lane child execs on macOS, it marks every descriptor above stderr close-on-exec.
- `CatchupCoordinator::tick` and the background catch-up loop queue the due repositories and start them while they hold the catch-up state lock. One reading of host pressure decides both. The prune of old webhook deliveries and the reads that decide what is due happen before that step.
- `foreman-test-support` exports `HANG_GUARD`, two minutes. The configured PR check, timed alert and Visual QA wake tests use it for every wait that ends as soon as its condition holds, and `wait_for_check_history` polls through `wait_until_async` instead of spinning on `yield_now`.
- `test_daemon_config` sets the host pressure poll to an hour, as it already does for the sync and revocation retry loops.

## Why

Stress runs of the Rust suites under parallel load found four causes of failure that earlier fixes had not removed.

`privilege::rundir::tests::flat_socket_removal_respects_locks_live_listeners_and_file_types` still failed on macOS after #2006: 15 of 400 local runs and four `check` runs on `main`. A child spawned by another test thread holds a copy of every open descriptor until it execs, so a listener that was already bound stayed reachable for a moment after the test dropped it. #2006 excluded spawns only while the socket was created. With the guard held for the listener's lifetime, 800 runs pass.

macOS has no `pipe2` or `SOCK_CLOEXEC`, so the standard library sets `FD_CLOEXEC` in a second system call. A child forked by another thread in that window keeps the descriptor after exec. A long-lived lane that inherits another spawn's pipe keeps it open until the lane exits, and that spawn, or the read of that child's output, blocks for the lane's lifetime. With the test lane `exec sleep 60` this is the 60-second stall behind the `foreman-e2e` and `broker_relay_e2e` failures on the macOS runners. A standalone reproduction stalled 17 times in 84,689 spawns, each for exactly the lifetime of the long-lived child, and never in 96,471 spawns once that child closed what it inherited. The same window can hand a lane a daemon socket. Lanes launched through `sudo` were already covered, because `sudo` closes inherited descriptors.

`tick` queued the due repositories, awaited the prune, and then started the queue. The background catch-up loop shares that queue and starts whatever it finds each time it runs. On a loaded host its first run could fall in the prune, so the background loop ran the sync and the tick reported no repository. Every test built on `CatchupRig` failed this way at its first tick, in 3 of 28 loaded runs of the `foremand` integration suite.

The configured PR check tests wrapped their whole body in a 10, 12 or 30 second deadline and each history wait in a 5 second one. `configured_pr_check_publication_is_issuer_bound_and_retries_without_rerunning` takes 1.9 seconds alone and exceeded its 12 seconds in 36 of 36 runs with six copies of the suite in parallel. #1823 had raised a sibling test from 12 to 30 seconds after it failed on `main`. A test daemon also polled the real host pressure every five seconds, so a change on the runner emitted an event that no test expected.

## Decisions

- The `foreman-ipc` guard stays a `#[cfg(test)]` read-write lock: listener tests share it, and the three macOS test commands take it exclusively across `spawn`.
- The lane child bounds its scan with `proc_pidinfo(PROC_PIDLISTFDS)` and no buffer, which reports the size of the descriptor table in one system call. `RLIMIT_NOFILE` is not a usable bound: it is 1,048,576 on a developer shell. A lock around every spawn would also close the window, but each spawn site in the daemon and in the tests would have to take it. Linux sets the flag atomically and is unchanged.
- Moving the prune ahead of the queueing would have closed the catch-up gap only on a single-threaded runtime. One lock scope closes it on both. A repository that a tick queued but could not start at once can still be started by the background loop.
- A deadline in these tests only stops a hung test, so it is one constant that exceeds a loaded run, not an estimate per test.
- Test daemons that inject no probe still sample the host once at start. With the native probe forced to report critical pressure, the `foremand` unit and integration tests passed, so the remaining builders were left alone.
