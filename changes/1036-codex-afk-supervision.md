# fix(coordinator): keep Codex AFK supervision in the active turn

## What changed

Codex AFK coordinators keep polling the watch reader within the active turn until the scoped goal completes, the founder stops them or a real blocker is reported. Event batches, empty polls and reattachment trigger fresh reconciliation. Hosts without continuation support refuse unattended startup before readiness or work begins.

## Why

A healthy watch can record PR events after the coordinator ends its turn, leaving those events and owed work unattended until another founder message.

## Decisions

Keep watch detection and AFK authority unchanged. Reuse the same attach arguments and the existing service offsets. Keep the synthetic host probe manual and outside the shared suite; accept read-only Git global options in its shim while preserving write refusals.
