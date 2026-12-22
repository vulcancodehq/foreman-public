# feat(visual): check scenario coverage before acceptance approval

## What changed

Acceptance-only scenario declarations report non-certifying captures, invalid reference frames and acceptance details absent from their references before Pair approval. Defective heads cannot receive delegated acceptance approval. Reference visibility uses the founder-only coverage helper and a private per-head content cache; dry runs only read it.

## Why

A declaration defect should be caught when its acceptance inputs change, before dependent UI PRs inherit impossible coverage obligations.

## Decisions

Keep declaration coverage separate from UI scenario validation. The helper assesses only the reference and writes no durable QA report or ledger entry. Concurrent cold cache misses may both call the helper; failed answers are never cached.
