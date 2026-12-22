# feat(planner): configure refinement ahead of free lane slots

## What changed

Add optional `lanes.refine_ahead` (integer ≥ 0, default `1`) to the contract and plan JSON. The coordinator refines for free slots plus the remaining lookahead buffer, counting every non-admitted ready issue against that buffer. Setting `0` preserves the previous free-slot behavior.

## Why

Keep a small buffer ready so the next lane can launch without waiting for refinement. Held ready issues bound the buffer without reducing refinement for free slots.
