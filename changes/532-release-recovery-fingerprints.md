# refactor(watch): persist emitted release recovery fingerprints

## What changed

Watch records release recovery fingerprints in `releaseRecovered`, evaluates recovery once per poll, and keeps `releaseCommits` for failure deduplication. Older saved states backfill recovery fingerprints once from their own window and remembered passes.

## Why

Persisting recovery identity removes inference from remembered passing commits and window slices while preserving startup and legacy suppression behavior.

## Decisions

Fresh baselines record recoveries already visible in their window. Fingerprints remain unbounded like the other durable deduplication sets. Lifecycle classification and admission rules are unchanged. A partial same-commit rerun that changes the failing check set can yield a new fingerprint and one additional recovery event.
