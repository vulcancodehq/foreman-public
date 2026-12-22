# feat(visual-qa): measure finding churn and support incremental rounds

## What changed

Classify later-round blocking findings against the prior assessed screen using stored pixels, without a model call or verdict change. Add read-only `visual-churn` backfill and optional default-off `visual_qa.incremental_rounds` policy.

## Why

Measure how often later Visual QA rounds discover unchanged findings before a founder chooses whether to enable incremental review.

## Decisions

Keep all repository settings unchanged. Fail closed on uncertain comparisons, reopen claimed fixes with unchanged pixels, and retain blocking structural/content findings outside changed regions. Existing stored results remain readable; older helpers fall back to full assessment. Older schemas cannot read new results carrying `churn`.
