# fix(reviewerd): separate job admission from backend session limits

## What changed

Each review or discussion uses one job slot. Split concerns run concurrently under the daemon-wide `max_concurrent_sessions` limit, which defaults to the total job limit.

## Why

A split review used to consume the repository's spare job slots. Separating the limits lets another PR enter the review queue while all three concerns run.
