# fix(pair): name the stage that expires a replay operation budget

## What changed

A replay operation-budget expiry now records the stage that expired in its
`timed_out` diagnostic, for example `Operation budget expired: recipe doctor`.
The live-process cleanup test gives its doctor readiness poll a longer bound
through its own recipe copy so a loaded runner no longer expires it.

## Why

Under the required Pair workload the cleanup replay occasionally timed out at
the five-second doctor bound. The generic `Operation budget expired` message
made a slow environmental stage indistinguishable from a process-cleanup
failure. The stage label identifies the expiring stage, and the test's own
bound removes the intermittent expiry without retries, tolerance or weaker
assertions.
