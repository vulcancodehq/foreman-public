# feat(planner): report what plan --record recorded

## What changed

`plan --record` now reports the timestamp, batch and absolute path of its journal entry in human and JSON output.

## Why

The coordinator can confirm what was recorded without reading the local journal.

## Decisions

The report is added only after the journal append succeeds. Plain plan output and the journal format remain unchanged.
