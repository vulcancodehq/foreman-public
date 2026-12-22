# fix(coordinator): verify a merged PR only after its lane exits

## What changed

The `pr-merged` event waits for a running lane to exit before verifying its merged PR.

## Why

The lane may still be fast-forwarding the checkout when the merge event arrives. Its `lane-exited` event verifies the PR once that work is done.
