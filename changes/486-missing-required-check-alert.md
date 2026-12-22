# feat(supervision): alert when an exited lane leaves a required check missing

## What changed

Status and watch report `required-check-missing` for an exited lane's armed PR after a five-minute grace period. The locally managed PR check remains with its runner, including while it waits for a slot. Watch remembers alerts per head and attempt across restarts. The coordinator resumes the lane through the existing stuck-lane ladder without asking.

## Why

A lane that exits before starting a required check can leave auto-merge waiting indefinitely. Current-attempt transport evidence now routes recovery to the existing transient transport rung.
