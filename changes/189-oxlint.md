# chore(ci): add Oxlint with its recommended defaults

## What changed

Added a `pnpm lint:code` script using Oxlint's default rules for the TypeScript code and fixed its existing findings.

## Why

Every implementer can now run the same code lint before submitting a PR.

## Decisions

Kept code lint as a separate script from `pnpm check`, as specified in #189.
