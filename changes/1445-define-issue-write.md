# refactor(cli): declare issue-write through define

## What changed

Declare issue-write flags and generated help through the shared spec. Move request parsing and output handling into src/issue-write while preserving usage lines, refusal behavior, exit codes and JSON results.

## Why

Remove duplicate flag declarations and keep command modules focused on wiring.
