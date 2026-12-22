# fix(runtime): restore 0o022 umask for lane and diagnostic child processes

## What changed

Foreman sets umask `0o022` when spawning lane commands and diagnostic checks.
`foremand lane-exec` applies the same mask before executing the lane harness.

## Why

Children inherited the daemons' private umask `0o077`. Build tools and tests
that expect standard file and directory permissions could fail.

## Decisions

Post-fork hooks confine the mask change to spawned processes. `lane-exec`
loads credentials and provisions `0o700` cache directories before setting
the harness mask.
