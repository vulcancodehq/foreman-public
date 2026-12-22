# feat(pair): publish reviewed performance workload digests

## What changed

Pair bot reviews capture declared dependency-free workloads at the reviewed head, record their obligations and contract digests, and publish digest markers from successful reviewer App checks. Discussions preserve the original round's record. Unavailable captures fail closed.

## Why

Foreman candidate tickets need a reviewer-owned workload digest that agrees with their own recapture. PR-body text cannot establish that binding.

## Decisions

Reuse the sweep sandbox without dependency installation. Bound capture data in reviewer prompts while hashing the full output. Keep shared digest vectors as data consumed independently by Pair and Foreman. The simulated scenario grades Pair's capture and publication plumbing; reviewer judgement remains unproven by a scripted backend.
