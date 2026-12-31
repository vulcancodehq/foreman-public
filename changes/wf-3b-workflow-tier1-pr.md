# feat(contract): add Tier 1 workflow diff classifier, PR landing verdicts, and historical fixtures

## What changed

`foreman_contract::workflow_gate` now accepts Tier 1 workflow commits after comparing each file with its live default-branch version. `classify_workflow_pr` says whether a PR that changes workflows may land unattended: `NoWorkflowChanges`, `Tier1Eligible`, `FounderHold` or `Unknown`. Nothing calls either function yet.

## Why

Autonomous sessions need to publish and land routine CI edits without gaining secrets, write tokens or new runners. The rules come from [design record 0005](../docs/design/0005-autonomous-workflow-publication.md).

## Decisions

- An existing call to a reusable workflow must keep its `uses`, `with` and `strategy`, because the called file can take its runner from an input.
- A `runs-on` that reads `needs` is refused, because an unlocked job could then choose the runner.
- An existing unpinned action may stay in its job, but a second use of it counts as added and must be pinned.
- `Unknown` takes precedence over `FounderHold`, and repeated entries for one path are `Unknown`.
