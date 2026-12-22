# refactor(body): read and splice issue sections through shared modules

## What changed

`src/foreman-block.ts` is the only reader of an issue's `## Foreman` block. It returns the block as absent, invalid (keeping its `design.for` number) or valid, and the planner, state, lint, run-check, measure, refine and design modules read through it. `src/body-splice.ts` holds the byte-preserving line offsets, section ranges, decision insertion and the nothing-else-changed guard. Refine, issue-write, decide, design and hold use it in place of their private splices. `src/issue-edit.ts` writes a body, reads it back and returns `verified`, `concurrent-edit` or `mismatch`; hold, decide and issue-write map that outcome to their existing refusal reasons. The refine draft and structure modules use the shared fence tracker from `src/body.ts`. Behaviour, flags and JSON output are unchanged.

## Why

The `## Foreman` block was parsed in nine places, and five places spliced sections by byte offset.

## Decisions

- A body with more than one yaml fence keeps its current reading (the first fence) in the shared reader. Making it invalid there would change planner results and lint findings, which this refactor keeps unchanged. Refine's draft check still requires exactly one fence.
- The nothing-else-changed guard runs when the edit is planned, so dry runs refuse with the same reasons as before.
