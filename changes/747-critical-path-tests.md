# test(critical-paths): cover health, command outputs and stale execution guards

## What changed

Extend health failure states, validate live command results against their closed schemas, cover planner date and whole-file conflicts, reject stale lane-death replay across execution replacements, and check Pair rebase approval publication on the new head.

## Why

Protect the critical-path behaviours identified by the test suite audit with direct assertions and mutation evidence, without changing production behaviour.
