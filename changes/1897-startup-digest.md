# feat(bootstrap): add a compact coordinator startup digest

## What changed

The coordinator reads `foreman bootstrap <repo> --startup --json` for its initial plan, authority readiness, and owed actions. The digest shows each notice message once and condenses healthy probes and matching authority coverage.

## Why

Combining four startup reads lowers the coordinator's context use before it starts processing events.

## Decisions

The startup digest uses a dedicated output-format-1 result. Its event cursor and owed actions derive from the same SQLite snapshot as the plan.
