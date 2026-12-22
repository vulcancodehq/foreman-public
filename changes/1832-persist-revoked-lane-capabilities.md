# fix(lanes): persist revoked lane capabilities across restart

## What changed

Foreman records unexpired lane capability revocations in SQLite and consults them when authorizing general lane RPCs. Resume records the previous binding as revoked in the transaction that moves the attempt to `resuming`. An unexpired matching capability can still retry parking the same PR.

## Why

A failed stop can leave a revoked capability bound to a running lane. A resume can also temporarily make a previous binding active. Persisted revocation keeps both bindings revoked across daemon restarts.
