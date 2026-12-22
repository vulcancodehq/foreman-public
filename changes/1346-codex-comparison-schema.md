# fix(pair): require details in Codex merge-base comparison schema

## What changed

Merge-base Visual QA comparisons emit a strict object schema with every model response property required, including `details`. Reviewers return an empty judgment array when no per-detail evidence is supplied.

## Why

Codex rejected the previous comparison schema before assessing images because `details` was absent from `required`, leaving successful base captures unavailable for comparison.

## Decisions

Use the existing strict object constructor for comparisons and keep the ordinary head schema unchanged. Empty judgments leave unmatched findings unknown; unchanged verified regions retain their deterministic pre-existing classification. Stored results, receipts and suppression policy keep their existing behavior.
