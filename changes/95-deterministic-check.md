# test(ci): make pnpm check deterministic under load

## What changed

Made run-loop pause and abort tests schedule their events relative to preparation and session start. Isolated the freshness mock's content log per snapshot invocation.

## Why

Slow filesystem preparation could let the old timers fire before the test reached the behavior under test. A 422 fetch could also leave a parallel mock child writing to the shared content log after the next test step removed it.

## Decisions

Forced delays reproduced both run-loop races before the fix and passed after it. The concurrent ledger writer's 200-run stress loop had no failure, so its timeout remains unchanged.
