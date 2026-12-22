# fix(runtime): unblock restricted lane launch and remove shutdown/BSD safety hazards

## What changed

Restricted lanes enter their workspace after sudo switches users. Resume checks the workspace as the lane user. Store shutdown drains queued writes even when a caller stops polling a pending write. Upgrade stages share files with the intended permissions on macOS.

## Why

The founder cannot traverse private lane directories. A parked writer could hold the queue capacity needed for shutdown. BSD `chmod` and `chown` treated a trailing option delimiter as a filename.

## Decisions

- Run `sudo` from `/` and use `env -C` before optional `TMPDIR` and Seatbelt arguments. Keep direct launches unchanged.
- Require an existing workspace for Git resumes. Allow creation only in directory-only mode.
- Keep waiting writers off the channel until they can enqueue immediately. Shutdown reserves one slot and closes admission to new writes.
