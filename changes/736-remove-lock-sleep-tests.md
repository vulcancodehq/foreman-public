# refactor(tests): remove redundant sleep-based ledger lock checks

## What changed

Remove the two launch contender tests, queued snapshot contender test, slow budget goal contender loop and slow process stop contender test. Retain the deterministic lock probes, launch gathering lock-file check and all other coverage unchanged.

## Why

The removed tests raced 300 ms sleeps against 100 ms ledger lock deadlines and could fail correct changes under machine load. Existing deterministic checks detect reads and process signals under the ledger lock without that timing dependency.
