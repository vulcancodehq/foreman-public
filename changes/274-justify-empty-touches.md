# feat(refine): require a reason for an empty touches list

## What changed

Refinement drafts must explicitly fill the touches footprint. An empty list needs a nonempty `Empty touches:` bullet in Choices made; apply and its dry run refuse drafts without it.

## Why

The old empty template placeholder became a valid lane when the contract began accepting empty footprints, allowing an unfinished draft to evade overlap checks.
