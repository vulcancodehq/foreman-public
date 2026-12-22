# fix(watch): reject stale lane death observations

## What changed

Watch validates the observed execution under the ledger lock before recording an exit or its pending replay. Notice replacements keep their running status and execution identity.

## Why

A notice can restart a lane within the same attempt while watch is polling. The older death observation must not overwrite the live replacement.

## Decisions

Keep pending-exit and ledger formats unchanged. Write accepted pending exits under the ledger lock before committing their exit transitions, preserving recovery after failed state saves or emission.
