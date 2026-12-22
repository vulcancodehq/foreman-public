# fix(refine): compare lane bases during dry runs

## What changed

Refine apply and refresh dry runs use the same GitHub base comparison as live commands. Apply accepts drafts behind unrelated commits and refuses when the comparison is unavailable. Refresh previews report the same cleared reasons as live refresh.

## Why

Release commits advance the default branch while drafts are in flight. Dry runs need the comparison to decide whether those commits affect the draft's lane.
