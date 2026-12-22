# feat(supervision): match merged lane PRs by branch

## What changed

Foreman uses the lane branch and a result-named PR when closing references have not appeared. It can close an open issue after validating its merged PR.

## Why

GitHub can merge a PR before it links the PR to its issue, leaving finished lanes handed back and their issues open.

## Decisions

The branch fallback uses a bounded same-repository PR window. The close action requires both `--close` and `--merged-pr`.
