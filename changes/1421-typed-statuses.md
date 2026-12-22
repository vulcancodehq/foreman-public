# refactor(planner): type in-process statuses and read the parsed refine draft

## What changed

Check results, lane thread starts and plan ready items carry a symbol-keyed status, so publication, the resume and notify exit codes, launch refusals and goal progress no longer match reason text. Refine's structure and apply stages read fields that `parseDraft` computes once. Plan tests share one config and issue factory, and the load-hold tests are one table.

## Why

Matching human-readable reasons couples behaviour to display text, and refine re-read raw markdown after it had already parsed the draft.

## Decisions

The statuses use symbol keys, which `JSON.stringify` skips, so JSON output and persisted formats are unchanged. The plan ready-item status is optional because journal and handover rows share the ready-item type and never carry it.
