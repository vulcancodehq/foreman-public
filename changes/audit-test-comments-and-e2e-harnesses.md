# chore(tests): share E2E fixtures and remove test narration

## What changed

Foreman and Pair integration tests share CLI launch helpers. The Pair reviewer
fixture uses Wiremock, and QA uses the shared bounded result reader and test Git
repository builder. The lease renewal test fails within the granted lease if no
heartbeat arrives. Workflow recipe tests wait for readiness and process exit
events.

## Why

Shared fixtures reduce duplicate setup, and event-driven waits remove polling
from the recipe exercise. The lease timeout bounds a missing heartbeat failure.

## Decisions

The CLI trickle test keeps real pacing to distinguish the absolute RPC deadline
from per-read timeouts. Vision result I/O failures use one operation-neutral
diagnostic with the underlying OS error.
