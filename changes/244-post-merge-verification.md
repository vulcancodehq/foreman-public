# feat(contract): define automated post-merge verification

## What changed

Define named `run_surface` checks and their post-merge result contract. Add a warning for legacy free text, a production environment allow-list key, and coordinator wording that leaves verification pending until a runner exists.

## Why

Post-merge checks are Foreman's responsibility. A live check does not require a separate human item.

## Decisions

Keep contract version 2 and accept legacy free text with a lint warning. Use `<recipe-dir>#<check-id>` for new references.
