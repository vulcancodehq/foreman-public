# refactor(tests): replace Foreman prose pins with mechanical checks

## What changed

Remove sentence assertions from Foreman skill, refine, lane, recovery and documentation tests. Check named schema fields, result parser keys and outcomes, refine markers, command names and flags instead; retain links, composition, dry-run pairing and Pair principles synchronization.

## Why

Prose edits should not require test changes; names consumed by code must stay valid.

## Decisions

The refine brief template is excluded: it does not contain the instruction markers, and changing it would alter runtime behaviour. Export the existing draft-gap vocabulary without changing parsing behaviour.

The final enumeration also removes remaining sentence pins from coordinator authority/recovery, Bug-reuse, diagnostic, planner, notification, CLI-documentation and activity-report tests. Named items and their existing runtime tests stay.
