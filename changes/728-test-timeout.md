# fix(test): terminate hung tests after a named timeout

## What changed

Foreman shared and serial runs, Pair, Workflow and CI use a 120-second per-test timeout. After a reported timeout, a watchdog kills the test process group within one second and exits with failure. Measured slow tests have explicit larger limits.

## Why

A test waiting forever with an active handle otherwise keeps the lane and CI waiting until their outer budget expires.

## Decisions

Use Node's structured reporter events to detect timeouts while retaining TAP output, rather than matching diagnostic text. The CI workflow change requires the founder re-sign path.
