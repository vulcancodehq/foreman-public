# feat(foremand): guard manual armed-PR parking with workflow classification

## What changed

- `foreman park-armed` and `pair land --park-armed` park a lane for an open, armed PR only after `foreman-relayd` classifies the PR at its live head as free of workflow changes or as Tier 1 only.
- If the PR needs the founder, or the relay is unreachable, inconclusive or answers for another head commit, `foremand` refuses with `conflict`. The lane keeps running with its capability.
- A merged PR still settles its lane without asking the relay.

## Why

Requested parking was the last path that accepted an armed PR without the relay's verdict. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).
