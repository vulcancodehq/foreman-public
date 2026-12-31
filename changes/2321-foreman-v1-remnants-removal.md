# docs(rfcs): add RFC for Foreman v1 remnants removal

## What changed

Added the verified canonical RFC `docs/rfcs/2026-12-31-foreman-v1-remnants-removal.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Checking the verified RFC into `docs/rfcs/` gives Epic #2309 and its leaves (#2310–#2313) a durable specification on `main` for `foreman lint` and `foreman refine` RFC grounding.

## Decisions

- Scope Foreman v1 removal to four non-breaking leaves (#2311, #2312, #2310, #2313) covering dead JSON-ledger schemas and stale docs, format-1/npm installer cutover branches, retired host/CLI shims, and the `contract: 1` migration diagnostic.
- Retain deprecated contract-2 keys (preserving Visual QA `policy_digest` and contract §10) and recent v2 Pair/sidecar shims (`IGNORED_KEYS`, `leftover_role_keys`) out of this v1 cleanup wave.
- Withhold auto-merge on this doc-only RFC PR for founder review.
