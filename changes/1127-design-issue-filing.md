# feat(design): file design issues with recoverable product blockers

## What changed

Added `foreman design` to report configured design work and default-branch scenarios. `--file` creates a ready design issue from a fixed template and adds its native blocker relation, with dry runs, read-back and recovery after interrupted writes. Refinement refreshes design lanes without drafting them.

## Why

Design work needs its own issue and lane while the product issue remains blocked. One idempotent App command keeps filing and recovery consistent.

## Decisions

The report always exits successfully with eligibility reasons. Filing refuses ineligible products, reconciles existing designs before creating, and reuses the directory recorded on earlier designs across product retitles. Only open Task issues carrying `spec: ready` can be adopted as existing designs; other marker matches are reported as untrusted and do not prevent filing a fresh design.
