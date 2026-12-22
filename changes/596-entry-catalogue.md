# refactor(entry): use catalogue target and status fields

## What changed

The entry reads target requirements from the selected route and chooses status commands from its returned invocation list. It retains repo-only intake, checkout mismatch handling, status argument shapes and sandbox-safe evidence reads.

## Why

Repeating the catalogue in the prompt lets routing guidance drift from the CLI. Keeping the catalogue as the source reduces duplicated instructions while preserving routing behaviour.
