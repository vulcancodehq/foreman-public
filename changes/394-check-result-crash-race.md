# test(checks): wait for the cleanup step before crashing a recorded-result run

## What changed

The recorded-result recovery test waits for the child's cleanup-start signal before killing it, then checks that the ledger contains the result. The child emits that signal as it enters its hanging cleanup step.

## Why

Polling for the result could kill the child between the ledger rename and lock release, leaving a lock that times out on restart. Entering cleanup proves the result-writing call has returned and released the lock.
