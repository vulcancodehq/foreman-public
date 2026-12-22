# feat(notices): persist queued causes and founder notifications

## What changed

Notify queues causes and flushes one ordered bundle per lane. Founder-notice records in-session notifications locally, status lists recent deliveries, and reconcile omits delivered Re-arm actions for the same attempt and head. Coordinator guidance uses the record instead of session counters.

## Why

Notice deduplication must survive coordinator compaction and process restarts.

## Decisions

A separate validated notices.json uses its own exclusive lock and atomic replacement, without holding that lock across delivery. Delivered entries expire after 30 days. Founder notifications record before messaging; lane notices mark only after a successful delivery.
