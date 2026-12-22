# refactor(cli): declare visual, check and diagnostic commands

## What changed

Declare the twelve Visual QA, check, diagnostic, measurement and design commands through the shared typed command spec. Generate their option help from the same declarations used to parse arguments.

## Why

Remove duplicated flag tables and help blocks while preserving usage lines, validation, output and lazy loading.

## Decisions

Add raw positional binding and trailing argv on repository checkouts. Keep command-specific validation and failure handling, named ledger writers and injected output.
