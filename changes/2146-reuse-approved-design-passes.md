# fix(qa): reuse unchanged approved_design passes without calling Vision

## What changed

The native Visual QA screen pipeline now reuses a completed passing run as soon as the full reuse key matches. It no longer compares pixels or calls the Vision model, even when the approved design differs from the screenshot. Only runs that carry the current `deterministic_routing_version` qualify. A missing or different marker, or a failed lookup, leads to a fresh assessment.

## Why

A reuse hit still went through the pixel comparison against the approved design. Designs rarely match a capture within tolerance, so unchanged screens cost another model call and could turn a pass into a failure.

## Decisions

- The marker check reads the `result_json` that the lookup already returns, so the store, its schema and the reuse key are unchanged.
- A failed lookup logs a warning and counts as a miss instead of stopping the run.
