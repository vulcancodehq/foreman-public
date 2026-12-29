# feat(coordinatord): reuse in-loop verifier session across corrections

## What changed

After a correction or a repair, `foreman-coordinatord` verifies the draft in the session of the earlier verification. The verifier gets the corrected draft and its own prior findings, and still returns a complete verdict with every touch and question.

The session is reused only for the same issue revision, base commit, judge profile, harness and model. An answer counts only if the backend reports the requested session. Otherwise, or if the backend refuses to resume, the coordinator discards the answer and runs a full verification, which needs its own wake.

## Why

Each verification after the first one read the issue and the code again from scratch.

## Decisions

- The session is kept in memory for one refinement pass. A restart, a retry or a daily deferral verifies in full, so the stored work keeps its format and an older release can read it.
- The judge runner reports a failed resume and never retries by itself, so each model process has one reserved job.
