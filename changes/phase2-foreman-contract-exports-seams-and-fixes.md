# refactor(contract): share verification and goal resolution primitives

## What changed

Exported Markdown amendment parsing, measurement diagnostics with JSON Pointers, and typed verification gates. The goal resolver rejects control-issue selectors and gives reconciliation a mode that includes matching closed issues. Planner admission uses local attempt counts for refusals and keeps the optional wire budget reserved for complete ledger evidence.

## Why

Shared pure helpers give downstream callers one implementation of these rules. Planning reuses its lint report, and amendment identity follows the actual decision heading.

## Decisions

Passed and waived verification gates both satisfy aggregation. The new gate types are available to callers independently of existing command output schemas.
