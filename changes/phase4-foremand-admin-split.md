# refactor(foremand): split admin handlers and unify authority receipts

## What changed

Split the founder admin handlers by RPC area. Authority checks now return the same canonical grant receipt that scope-amendment writes verify, including when a role authorizes the action. Decision IDs use an explicit encoding of the normalized request and authority evidence.

## Why

Role-backed checks returned receipts that the scope-amendment parser refused, so an authorized coordinator could not submit the receipt as returned.

## Decisions

The shared tracker formatter uses the current policy revision in receipts. The decision ID for an explicit grant still includes that grant's own revision.
