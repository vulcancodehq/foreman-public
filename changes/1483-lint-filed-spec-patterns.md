# feat(lint): warn on production checks and unlinked sibling specs

## What changed

Lint warns when agent specs require production access, an Epic has production effects without an ordered human verification leaf, or interacting siblings do not reference or depend on each other.

## Why

Filed specs need deterministic checks for production verification ownership and cross-leaf coordination before lanes start work.

## Decisions

All three checks are warnings over fixed phrases or structural proxies. Production scans exclude limits, dropped choices, non-applicable categories and Done-when coverage maps. Classification and path/symbol overlap live in acyclic helpers, with compatibility exports for existing callers. Contract version 2 and error-only admission gates stay unchanged.
