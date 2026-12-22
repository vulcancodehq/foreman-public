# fix(supervision): route CLEAN disarmed PRs to lane or founder action

## What changed

Watch and status report CLEAN, checked PRs left disarmed by a running or exited lane after a five-minute grace. The coordinator notifies a running lane to re-arm its own PR without spending an attempt, or notifies the founder when the lane cannot act.

## Why

An approved and green PR could otherwise remain silently unmerged after its lane disabled auto-merge. Non-required local verification must not delay re-arming.
