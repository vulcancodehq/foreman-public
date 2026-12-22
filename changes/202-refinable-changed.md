# feat(watch): wake the coordinator when the refinable set changes while idle

## What changed

Watch now emits `refinable-changed` when the refinable set changes while no lane runs. The coordinator can also try the next untried candidate in the same wake when refinement ends without a tracker write.

## Why

A hold or a failed draft could leave other refinable items idle until the founder spoke.

## Decisions

Use the watch state diff for tracker changes and a per-wake continuation for no-write endings.
