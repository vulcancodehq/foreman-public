# feat(planner,supervision): add spec_hash staleness detection and persist lane skill

## What changed

Refinement records a digest of the merged specification. Edits to the specification return ready issues to refinement, and checking off Done-when items preserves freshness.

Foreman records each new lane's skill in SQLite, exposes it in `lanes --json`, and reuses it on resume. Legacy lanes use the skill configured for their issue role.

## Why

Planning can detect scope changes even when the Git base is current, and resuming a lane keeps the skill chosen when it launched.
