# fix(refine): write repaired Foreman fences in block-style YAML

## What changed

Repaired empty or malformed Foreman fences now use block-style YAML. A regression test checks exact output with and without a recoverable date gate.

## Why

The salvage path started from an empty flow map when it found no date gates, so it wrote the entire repaired lane on one line.

## Decisions

Clear the root flow setting only for new or salvaged documents. Valid existing fences retain their formatting and comments.
