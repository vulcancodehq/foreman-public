# fix(refine): preserve intake markers when applying drafts

## What changed

Refinement carries the live issue's intake markers through section replacements, keeping each distinct marker exactly once. Markers in untouched sections stay in place; drafts cannot add or replace them.

## Why

Losing the marker prevented a retried intake from finding an already refined issue and could create duplicate work.

## Decisions

Keep marker handling inside the body merge so writes, dry runs and lint share the same final body. Leave the intake marker format and candidate matching unchanged.
