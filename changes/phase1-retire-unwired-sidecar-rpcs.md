# refactor(sidecars): retire unwired RPCs

## What changed

Removed `broker.capability.register`, `relay.rest`, `relay.git`, `qa.coverage`, `qa.screens`, `qa.findings`, `qa.churn`, and `diag.status`. The relay integration tests now exercise capability binding, live revocation, token redaction, keepalive, and response size limits over `relay.graphql`.

## Why

These operations had no production callers. Removing them reduces the surface exposed by the isolated daemons.

## Decisions

Diagnostic jobs retain the state needed by `diag.cancel`. Recipe parsing still validates the v1 `launch`, `doctor`, and `cleanup` blocks. Existing relay configuration files can still specify `git_base_url`.
