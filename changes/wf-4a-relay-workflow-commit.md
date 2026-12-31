# feat(relayd): add workflow host policy, broker client, and pair push routing

## What changed

- `relayd.json` accepts a `workflows` block, which is off by default. It lists the Tier 1, Tier 2 and denied workflow paths and the hosted runners of each repository. `relay.policy` reports the paths when the block is enabled.
- The relay's broker client can request the workflow push and merge tokens. Nothing calls it yet.
- `pair push` sends granted workflow files to the relay as a separate `relay.workflow_commit` request. If a push also has other changes, those are committed first and the workflow commit follows. `pair push` still refuses ungranted workflow files, workflow deletions and workflow files on `pr-pictures`.

## Why

These are the parts that a lane needs before it can publish a workflow change that its issue names. The relay does not serve `relay.workflow_commit` yet, and no lane receives workflow grants, so behaviour does not change until later PRs add both.

## Decisions

- A mixed push creates two commits. If the second one fails, the error names the first commit so that the lane can continue from the branch tip.
- Enabling `workflows` without an explicit repository and path is refused, as are wildcards and repeated entries.
