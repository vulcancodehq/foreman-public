# feat(journal): retain append-only lane attempt history

## What changed

Ledger checkpoints append private launch, resume, notice, exit and end events. Journal occupancy uses every recorded attempt, preserves time across notices and excludes stopped intervals. Older lanes retain a latest-row fallback.

## Why

Replacing a process for a notice resets the ledger start time and hid earlier running time. A durable history makes attempt durations available without reconstructing archived transcripts.

## Decisions

Infer transitions under the existing ledger lock without changing writer call sites. Append after the durable ledger write; an append failure propagates, and a crash between the two writes can lose events. History contains only event time, repository, issue, attempt, event kind and resulting status.
