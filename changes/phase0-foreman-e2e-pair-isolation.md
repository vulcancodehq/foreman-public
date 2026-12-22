# refactor(e2e): extract pair-cli multi-daemon suites into foreman-e2e

## What changed

The `foreman-e2e` workspace crate runs Pair's end-to-end tests against the Foreman daemons. `pair-cli` keeps its local command and mock Unix RPC tests.

## Why

Standalone Pair test builds no longer compile the daemon stack. The workspace test suite still exercises the same end-to-end paths.
