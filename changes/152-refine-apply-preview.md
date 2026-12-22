# fix(refine): show new sections once and report a dropped Open questions

## What changed

The human apply preview shows a new section heading once as an added line. It also reports when an accepted Open questions section is omitted. JSON output includes a `dropped` list.

## Why

The preview previously suggested a duplicate heading and did not disclose that `## Open questions` with `None.` would be dropped.

## Decisions

Keep the merged issue body and section changes unchanged. Report the omitted section from the apply output after validation succeeds.
