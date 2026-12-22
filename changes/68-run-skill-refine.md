# feat(coordinator): refine refinable items in foreman-run episodes

## What changed

The coordinator skill now takes one refinable item after its launch pass, refreshes a harmless stale spec or drafts and applies a reviewed spec, and escalates founder decisions.

## Why

Draft and stale specs can progress during ordinary run episodes without delaying ready work.

## Decisions

An empty launch batch continues to refinement. A refresh skips drafting when the existing choices still hold.
