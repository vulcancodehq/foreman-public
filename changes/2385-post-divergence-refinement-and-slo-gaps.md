# docs(rfcs): add RFC for post-divergence continuation, refinement parity, and admission SLO visibility

## What changed

Added the independently verified canonical RFC `docs/rfcs/2027-01-01-post-divergence-refinement-and-slo-gaps.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Checking in the verified RFC gives upcoming implementation work a durable canonical specification on the default branch for `foreman lint` and `foreman refine` RFC grounding.

## Decisions

- Adopt Option A across all three RFC decisions: align post-divergence review continuation with ordinary follow-ups plus base-ref fallback (PR 1), enforce `Callers:` parity on `architecture` drafts without a single-citation RFC gate (PR 2), and split `foreman activity --slo` into two exact observed buckets while keeping `.github/foreman.yml` at `refine_ahead: 0` (PR 3).
- Defer `declaration_paths` disjoint open-PR lookahead, per-section RFC disposition gating, and cold-vs-inter-wave SLO attribution based on cross-model verification findings.
- Leave this documentation-only RFC PR open and unarmed for founder review and merge.
