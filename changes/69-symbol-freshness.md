# feat(planner): stale path#symbol entries only when the symbol changed

## What changed

Compare top-level declaration text for symbol-level lane entries when checking freshness. Bound live contents reads to 10 changed files per lane base, and use the same rule in refine.

## Why

Edits to unrelated declarations in a shared file should not send a lane spec back to refinement.

## Decisions

An absent symbol at both commits stays fresh. Missing or unreadable file text uses the existing whole-file rule.
