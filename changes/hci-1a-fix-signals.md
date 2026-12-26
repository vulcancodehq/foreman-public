# fix(vps-observe): eliminate macOS /bin/sh trap race in signal and silent-stream tests

## What changed

The silent source of the `vps-observe` signal and stream tests is now one small Perl fixture. It blocks `SIGTERM` before it prints its line, then waits with `sigsuspend`. It starts no child process.

A source that misses `SIGTERM` now fails its test after 15 seconds instead of 10 minutes.

## Why

The former shell source could receive `SIGTERM` after it printed its line and before `wait` started. On macOS, `/bin/sh` then stayed in `wait` without running its trap, so the test hung until `SIGKILL` and turned `main` red.

## Decisions

The fixture uses `/usr/bin/perl`, which macOS and the Linux runners provide, because a shell cannot unblock a signal and wait for it in one atomic step.
