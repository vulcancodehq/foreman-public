# feat(foremand): guard PR landing with 4-state workflow classification

## What changed

- Before `foremand` arms or merges a PR, previews `foreman rearm` or parks a lane after approval because its PR is already armed, `foreman-relayd` classifies the PR at its exact head.
- A PR without workflow changes lands as before. One with only Tier 1 workflow changes lands through `relay.workflow_land`, by squash only. If GitHub reports a clean status, `foremand` checks the required checks and its authority again, then asks the relay to merge.
- A PR that needs the founder is refused. An inconclusive answer, another head commit or an unreachable relay also lands nothing, and an arm owed after approval is tried again.
- Disarming never asks for a classification, and `disable_auto_merge` refuses before one.
- `foreman rearm` exits `1` for a definite refusal and keeps `2` for failures that decided nothing.

## Why

A lane could arm a PR and then push a workflow file, and `foremand` would have confirmed or landed it without the relay's verdict. See [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

## Decisions

- A host whose `foreman-relayd` is down can no longer arm or merge any PR through `foremand`, because it cannot rule out workflow changes.
- A founder hold settles the arm owed after approval. An inconclusive verdict keeps it owed, so that a failed GitHub read does not strand the PR.
