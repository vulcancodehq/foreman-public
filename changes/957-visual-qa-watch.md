# feat(visual): schedule per-head QA classification and gate refresh

## What changed

Added `run-visual-qa`, optional watch scheduling, durable bounded QA attempts and recovery, QA events and advisory status rows. Reused the existing identifier-only QA helper transport.

## Why

Every enrolled same-repository default-branch PR head needs classification and gate refresh, including late reviewer approvals. Non-UI successes publish a gate; UI work explicitly reports the missing replay environment until the later rollout splits.
