# fix(docs): remove stale Pair delegation docs and dead wrappers

## What changed

- The architecture, isolation and Visual QA pilot docs no longer describe the retired Pair delegation keys as active.
- `foreman-reviewerd` and `foreman-runtime::subprocess` no longer export env-allowlist helpers that nothing calls.
- `foreman-bench` uses the default mirror authentication of `LaneLifecycle` and no longer depends on `foreman-git`.

## Why

The closure review of Epic #2132 found these leftovers. Runtime behaviour does not change.
