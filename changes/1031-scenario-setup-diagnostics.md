# fix(ci): report synthetic scenario setup failures with setup context

## What changed

A command that fails to spawn or exceeds its timeout in `scripts/scenarios/sandbox.ts#checked` now throws an error naming the command, its arguments, the working directory, the timeout and elapsed milliseconds. The original spawn error remains the cause and keeps its code. `checked` accepts an optional trailing options object to shorten the timeout, which a seam test uses.

## Why

The intermittent `spawnSync /usr/bin/git ETIMEDOUT` seen while validating #1024 arrived as a bare error with no command, directory or timeout, so it could not be told apart from a scenario behaviour failure. The stall's cause is unknown and moved to #1040; this change makes the next occurrence diagnosable.

## Decisions

Follows issue #1031 decision D1: only the deterministic reporting narrows into this issue, while reliable setup waits for a labelled occurrence in #1040.
