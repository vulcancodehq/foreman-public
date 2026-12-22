# fix(supervision): fix launchd ProcessType/PATH, kqueue P_SUGID, and sudo kill env

## What changed

- Added explicit `LaunchdProcessType` (`Interactive`/`Standard`/`Background`) to `LaunchdSpec`, updated `foremand` (`Interactive`) and all five sidecar plists (`Standard`), added `PATH` to `qad`/`diagd`, and added `--render-launchd` to `brokerd`/`relayd`.
- Updated macOS `KqueueSupervisor` to verify `start_time_ns` on external watches, evict stale entries on PID reuse in `watch_existing` and `register_owned` (upgrading same-PID `ExternalPollFallback`), and fall back to identity-verified polling on `EVFILT_PROC` `EPERM`/`EACCES`; updated `build_sudo_signal_argv` to run `/usr/bin/env -- <kill_or_helper>`, rejected `=`/NUL in `SudoSignalAuthority::validate()`, and fixed `signal_with_authority` / `run_sudo_signal` to propagate `PidReused`/sudoers errors while draining root-owned `sudo` PGIDs cleanly.

## Why

- `ProcessType: Background` throttled daemons under App Nap, missing `PATH` broke `qad`/`diagd`, `EVFILT_PROC` `EPERM` aborted `foremand` startup on live `SudoOnce` lanes, and missing `/usr/bin/env --` plus error swallowing broke restricted-lane stops.

## Decisions

- Kept `process_type` explicit on `LaunchdSpec`, drove macOS `EPERM` fallback via conditional `kevent` timeouts, and checked effective UID plus live PGID members before treating a root-owned `sudo` PGID error as drained.
