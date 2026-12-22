# refactor(harness): share read-only review and vision drivers

## What changed

Review and vision use shared zero-Tokio harness drivers for isolated invocation,
provider-scoped credentials, and structured output. Claude reviews use canonical
permissions and disable hooks and MCP servers. Vision assessments request a
strict schema and Codex writes its result to a private file.

## Why

Shared isolation rules keep credentials scoped to their provider and keep
subprocess prose and diagnostics out of structured assessment results.
