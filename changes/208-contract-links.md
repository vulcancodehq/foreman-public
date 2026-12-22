# fix(contract): keep CONTRACT.md links inside the contract package

## What changed

Use repository URLs for the two CONTRACT.md links that leave `contract/`. Check that relative links stay inside that directory and repository URLs point to existing files.

## Why

The contract's links should resolve in the repository, the published foreman package, and a future standalone contract package.

## Decisions

Keep the link text and surrounding contract prose unchanged.
