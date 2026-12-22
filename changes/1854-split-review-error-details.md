# fix(reviewerd): preserve sanitized split review error details

## What changed

Failed split reviews include bounded backend diagnostics in Pair results and reviewer logs. Antigravity errors include details from the error event or unsuccessful result.

## Why

Operators need to distinguish a subprocess exit, an invalid response and a provider failure when a split review blocks a pull request.

## Decisions

#1854 revises the split-review error handling from #1670. The daemon scrubs backend errors before recording them, and Antigravity scrubs brokered credentials before clipping event diagnostics.
