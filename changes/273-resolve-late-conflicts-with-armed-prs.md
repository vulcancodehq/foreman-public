# feat(coordinator): resolve late lane conflicts with armed PRs

## What changed

The coordinator lets an armed lane land first and stops the other lane. When both PRs are armed, it disarms the later lane's PR before stopping and holding it. A new late-conflict disarm mode validates running lanes and persists a marker before the GitHub write. Matching PR heads suppress stuck-disarm alerts; the merged-dependency notice instructs the held lane to rebase, push and re-arm.

## Why

Late conflicts between running lanes can be resolved without a founder escalation while preserving the hold and recovery instructions on GitHub.
