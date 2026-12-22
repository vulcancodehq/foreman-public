# fix(coordinator): keep a late-conflict hold quiet after a head push before stop

## What changed

Watch and status suppress disarmed alerts while a lane remains stopped from its late-conflict hold, even if its PR head changed before stop. Notify refreshes the held marker to the open PR’s current head before recording the relaunch.

## Why

A push between disarm and stop could leave a stale marker and raise an alert for a held lane that Foreman cannot re-arm. Refreshing on notify keeps recovery quiet until the lane pushes its rebase; later unrelated disarms still alert.
