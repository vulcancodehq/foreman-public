# fix(foremand): settle stopped lanes whose macOS process group has exited

## What changed

A `term` stop now settles a lane when macOS refuses to signal its process group because every member is a zombie or still exiting. The lane reaches `exited` and releases its build slots, port lease and temporary directory.

## Why

macOS `killpg` returns `EPERM`, not `ESRCH`, for such a group. Foreman read every `EPERM` as a live survivor, so the lane stayed `running` and kept its resources.

## Decisions

The check reuses `is_exited_group_denial` from `foreman-runtime`. A failed process-table scan, an invalid group or any live member still counts as a survivor. Linux behaviour is unchanged.
