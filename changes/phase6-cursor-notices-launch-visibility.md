# fix(supervision): align event cursor, deliver _global events, surface failed launches and auto-ack notices

## What changed

Repository-scoped cursors and event streams include host-wide events. Failed launches record their stage and cause in logs, the watch stream, and `reconcile`. Batch launch errors report every failed issue, and `foreman launch` advises how to inspect lane state after a timeout.

Issue notices clear on issue or PR closure. Lane resume and retirement clear operational notices. Operators can acknowledge any notice with `foreman notify --ack`. Informational notices remain visible in `reconcile` with exit status `0` when they are the only findings.

## Why

Coordinators need to resume from a cursor they can reach, see when a launch fails, and distinguish unresolved work from informational notices.

## Decisions

Launch RPCs allow eight minutes for the first issue to cover the existing restricted provisioning budget, plus thirty seconds per additional issue. Provisioning diagnostics print command step names with arguments redacted.
