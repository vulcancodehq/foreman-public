# feat(verify): add TLA+ formal model for foreman-store writer actor and shutdown concurrency

## What changed

The offline formal verifier now checks bounded writer admission, graceful drain, panic handling, and resumable shutdown for `foreman-store`.

## Why

The mutation checks reproduce the #1639 stalled reservation and dropped-write regressions, and detect writes executed during panic cleanup.

## Decisions

Use a two-slot FIFO and three clients so TLC can explore blocked admission and late sends without assuming clients keep polling.
