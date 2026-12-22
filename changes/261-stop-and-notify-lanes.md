# feat(lanes): stop and notify sessions without spending attempts

## What changed

Add `foreman stop` and `foreman notify`, with dry runs and JSON output. Stopped sessions keep their planner slots and allocations. Notices resume the recorded session, keep the attempt count, and use a separate per-attempt cap of three and collision-free archives. Status, lanes, handover and watch recognize stopped sessions.

## Why

Coordinator notices and deliberate pauses are not failed attempts. They need a separate path from stuck-lane recovery.

## Decisions

Keep local ledger version 1 with additive `stopped` and optional `notices` fields. Older Foreman versions reject a ledger containing a stopped lane. New attempts reset notices through `upsertLane`; notice deliveries update the existing attempt. Harness continuation is checked at runtime; tests use injected processes rather than real Codex or Claude sessions.
