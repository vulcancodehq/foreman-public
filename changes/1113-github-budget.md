# feat(github): track shared GitHub budgets and component usage

## What changed

Transport calls record credential, component and rate-limit observations in a machine-wide budget file. Status reports the observed remaining budget, reset time and calls over the preceding hour in human and JSON output.

## Why

Coordinators for several repositories share GitHub credentials. Shared measurements show which work consumes their budget and provide the evidence for later deferral and write guards.

## Decisions

Capture response headers without extra sampling calls. Preserve filtered and paginated gh output and record counts when headers are unavailable. Storage failures log a diagnostic while preserving the request result. Deferral and write guards remain in #1117.
