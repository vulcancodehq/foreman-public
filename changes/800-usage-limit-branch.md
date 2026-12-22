# fix(lanes): continue usage-limited PRs on unnumbered branches

## What changed

Usage-limit relaunches can continue the single same-repository closing PR when its branch does not follow the lane naming pattern. Branches naming another issue and all existing continuation gates remain refused.

## Why

The closing issue link identifies the existing work even when a lane or founder chose a different branch name.
