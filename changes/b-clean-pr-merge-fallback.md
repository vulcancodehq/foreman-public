# fix(supervision): fall back to head-pinned merge when arming already-clean PRs

## What changed

`foreman rearm` and post-approval arming try a direct merge when GitHub reports that a pull request is already `CLEAN`. GitHub checks the evaluated head before merging. After approval, Foreman parks and stops the implementer lane. The merge webhook or catch-up sync records the merge commit and verifies the lane.

## Why

GitHub refuses to enable auto-merge when the pull request can already merge. That left eligible pull requests open and implementer lanes running.
