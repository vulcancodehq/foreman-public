# feat(launch): record the admitting plan without a separate reload

## What changed

Live launches accept `--record` to journal their admitting plan. Dry runs and refused launches record nothing, including refusals at the final budget check. Queue and cancel modes reject the flag.

The coordinator records each live launch directly, and the command reference documents the flag.

## Why

Coordinator launch passes no longer need a separate `plan --record` snapshot load before launching the reviewed batch.
