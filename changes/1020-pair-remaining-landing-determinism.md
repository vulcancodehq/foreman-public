# fix(pair): remove remaining real deadlines from merged landing tests

## What changed

Route the remaining merged-outcome landing tests through a deadline-free helper with a finite fake-GitHub read budget. Include reads already consumed when a fixture is reused, preserving its snapshot progression.

## Why

A busy machine could exhaust the five-second landing deadline before reaching the scripted merged snapshot. Merged outcomes now depend on the scripted state, while deadline-driven and refusal cases retain their existing behavior and assertions.

## Decisions

Keep production landing behavior, the already-fixed merged cases and the virtual-clock shadow-QA case unchanged. Retain the shortened-timeout regression seam and exercise empty-check recovery across open snapshots before merging.
