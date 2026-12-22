# feat(visual): publish head-bound classification attestations

## What changed

Add `visual-attest` to derive trusted PR classification, validate UI obligations through installed Pair and publish an idempotent Foreman App check on the head. Ship the versioned Pair attestation interface and CLI result schema. Reserve Visual QA contexts as PR-only for repositories declaring `visual_qa`.

## Why

The QA gate needs an auditable, trusted classification without reading Foreman's local state. PR-only checks must not hold default-branch health or release recovery open.

## Decisions

Bind the merge base and canonical policy/evidence digest without the default-branch tip. Reconcile lost create responses and update the newest matching App-issued run in place. Unknown or degraded evidence remains unknown. Completed-run PATCH acceptance remains a coordinator post-merge check.
