# feat(pair): resolve repair findings individually within a detail

## What changed

Repair assessments match findings by reference-region overlap or hash identity, resolving corrected findings even when their acceptance detail still has other discrepancies. Status and handoff list resolved, open and new finding ids for every round. Legacy journals remain readable and validate under their original rule.

## Why

Whole-detail resolution hid partial repair progress and accumulated stale findings when descriptions changed.

## Decisions

Keep assessment verdicts and finding identity unchanged. Persist optional match ids and recompute them during validation; blocked and inconclusive assessments resolve nothing.
