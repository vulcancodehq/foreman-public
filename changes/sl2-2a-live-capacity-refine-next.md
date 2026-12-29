# feat(refine): backfill live free capacity and retire closed writes in refine --next

## What changed

`foreman refine --next` accepts `--tried`, `--written` and `--in-progress` without `--count`. It then fills the capacity that is free now, and reserves each in-progress or open written issue once. An explicit `--count` still caps the wake's total.

A running lane or an earlier tracker write no longer ends the wake. A written issue stops reserving capacity when it closes.

## Why

A wake stopped drafting when its first lane launched. It also stayed locked to its first count after merges freed slots, and a written issue that merged and closed took a free slot again.

## Decisions

With an explicit `--count`, closed written issues still count towards the wake's total. Only the live capacity releases them.
