# feat(refine): draft and apply lane specs just in time

## What changed

Added a read-only drafting brief and reviewed apply and refresh commands for issue lane specs.

## Why

The coordinator needs current main and neighboring lane context to refine issues without editing YAML by hand.

## Decisions

Code owns base, timestamp, YAML serialization, validation and writes. The coordinator owns the content and any judgment that a stale spec is still valid.
