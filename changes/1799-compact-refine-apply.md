# feat(cli): make refine --apply dry-run and json output compact by default

## What changed

Refine apply dry runs show affected sections and line counts. JSON apply results use those counts for previews and live writes. Pass `--diff` to include full before/after section text.

## Why

Coordinators can review apply results without loading entire changed sections into their context.

## Decisions

Output format 1 accepts both compact and full `changes` entries. The counts match the nonempty lines in the full section diff.
