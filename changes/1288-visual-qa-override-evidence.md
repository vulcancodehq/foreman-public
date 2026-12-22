# feat(visual): record merge-base evidence for QA overrides

## What changed

Cleanup failures retain their replay stage and head verdict. Base-stage failures permit explicit retries on the same head. Failed assessments record bounded per-detail base evidence; delegated overrides admit only evidenced cleanup failures or wholly pre-existing findings.

## Why

An override must distinguish a tool failure or a gap already on the base from a new defect in the pull request.

## Decisions

Base detail judgments reuse the existing reassessment call, capped at 64 findings. The ordinary assessment verdict stays unchanged. Unsettled failed assessments supply no override evidence. Gate refreshes recheck the latest failed receipt and its base capture so retained overrides cannot hide new findings. Cleanup and per-detail evidence remain private ledger fields. Base cleanup failures currently follow failed head assessments and still refuse cleanup overrides. The trusted QA copy needs updating after the Pair release.
