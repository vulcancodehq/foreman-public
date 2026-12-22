# refactor(test): consolidate broker, store, and RPC test harnesses

## What changed

Broker integration tests share a fake token issuer and socket harness. Store integration tests share a temporary SQLite fixture. Relay, reviewer, and Pair tests reuse the shared RPC and Git helpers.

## Why

The shared helpers remove setup duplicated across test suites and make cleanup and token expiry consistent.

## Decisions

The broker and store helpers are available through a test-support feature. The shared RPC helper accepts an existing connection for tests that exercise connection reuse.
