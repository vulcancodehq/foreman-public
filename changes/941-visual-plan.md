# feat(plan): report trusted visual obligations and flagged Pair validation

## What changed

Plan reports visual obligations from actual PR paths and trusted policy, with explicit Pair validation through `--validate-visual` and a process-free preview. Acceptance edits invalidate affected obligations; missing evidence and validator failures remain owed.

## Why

The later visual merge gate needs obligations and per-head review identities that PR edits and label changes cannot bypass.

## Decisions

Classification stays pure and separate from optional process execution. Reference bytes are re-read at the pinned default-branch SHA and verified before temporary materialization. Repositories without visual policy keep their existing output.
