# fix(github): retain and attribute budget spend under contention

## What changed

Budget records that cannot take the shared lock or complete a write enter a private pending log. Recording drains that log with replay deduplication and admission reconciliation; status includes pending calls without writing. Optional version-1 spend rows attribute charged work to a repository and command, separately from request counts.

Unauthenticated core observations appear under their own credential and cannot defer operator or App reads, including when a legacy ledger already contains a 60-limit observation.

## Why

Contended writers dropped telemetry and left reservations unsettled, hiding the busiest callers. Unauthenticated responses could also falsely exhaust the operator's recorded budget.
