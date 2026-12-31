# feat(relayd): add typed relay.workflow_commit RPC and isolation tests

## What changed

- The relay serves `relay.workflow_commit`, which commits granted `.github/workflows/*` files to the lane's own issue branch. It checks the lane capability, the host policy, the grants and the branch, then compares each file with the live default branch.
- The relay requests the workflow push token only after every check passes, and removes it from every reply. It uses the ordinary lane token to read GitHub.
- A request that passes the file checks but names a branch that does not exist gets `branch_not_found`, so `pair push` can create the branch and retry.

## Why

Lanes need one narrow way to publish a workflow change that their issue names. `relay.graphql` still refuses every workflow file. No lane receives workflow grants yet, so nothing can use the operation until a later PR adds them.

## Decisions

- One query reads the branch tip, the default branch and the base files, so that all of them describe the same moment.
- Symlinked, truncated or non-text base files count as unreadable and are refused.
- Tier 2 files are accepted only when the relay is PR-only.
