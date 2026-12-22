# feat(lanes): schedule Pair's sweep from foreman.yml

## What changed

Adds an optional sweep policy and macOS `foreman sweep --due` command. It schedules the installed Pair shadow sweep, respects control pause, interval and rolling spend, recovers interrupted dispatches, and reports policy and spend in status. Documents an hourly launchd user agent.

## Why

Repositories can schedule bounded codebase sweeps with their own policy, without filing issues or sending sweep settings to implementer lanes.

## Decisions

Unknown cost counts as the full weekly cap. Pair 0.29.0 or newer and a Claude alias are required. Claims and finalization hold short ledger locks; Pair runs outside them. Adopting a policy and loading launchd remain founder steps.
