# refactor(protocol): share wire enums and response types

## What changed

Foreman now shares enum definitions, broker limits, lane lifecycle helpers, and response types through `foreman-protocol`. RPC debug tests cover nested credential fields and verify that ordinary payload details remain readable.

## Why

Shared definitions prevent drift between RPC, the planner, and SQLite. The debug tests protect credentials such as broker signing secrets and provider keys from log exposure.

## Decisions

Broker health preserves both numerical and UUID generations and forwards role-specific telemetry through bootstrap. Decision and issue-write gate steps have distinct allowed values because only issue writes can add the gate. The contract crate owns goal validation and the configuration represented in refinement briefs.
