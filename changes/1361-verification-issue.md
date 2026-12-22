# feat(measure): track post-merge performance verification

## What changed

File idempotent verification Tasks for merged performance obligations, preserve parentage and gate dependencies, publish confirm receipts and close only after every root passes. Confirmed failures file a deduplicated Bug under the declared policy. Replaying a previously filed failure reuses its Bug after closure; a later confirmation can file a new Bug. Status lists owners, due dates and overdue confirmations; verification work stays outside lane admission and refinement.

## Why

Measurements owed after release need an open, visible record and a deterministic response to shortfalls.

## Decisions

Accepted budgets and the invalid-run policy come from the merge commit. Filing validates the persisted root declarations before any writes. GitHub App receipts supply confirmation history. Local short reservations protect issue and receipt creation; partial relation and close writes can be retried. The coordinator performs the live manual workflow after merge.
