# test(lanes): reproduce stdout loss for a notified lane

## What changed

Add hermetic stdout lifetime checks for notify replacements and fresh launches after their driver processes exit, plus a boundary-to-broker relay check. A fake harness writes 4 KiB every 20 ms, records write errors and its stdout kind, and must reach its own deadline with every byte captured.

## Why

Field lanes reported broken-pipe panics after coordinator notices. These checks establish bounded evidence before changing the spawn or relay chain.

## Decisions

Keep production code unchanged. The normal check uses a 2-second window; `FOREMAN_LANE_STDOUT_SECONDS` can lengthen it for bounded investigation. The synthetic relay does not exercise sudo or the pipe between separate OS users, so passing checks cannot clear that field path.
