# feat(authority): refuse covered founder notices and approval requests

## What changed

Blocked-step founder notices and approval requests require an action class and refuse when authority covers that class for the issue. Grantable classes require an issue; reserved classes may use a PR alone. Results report authority decisions, including dry runs. Other notice causes and approval modes reject the new flag.

## Why

Delegated calls must not pull the founder into a notice or approval request when the coordinator can act under its covering authority.

## Decisions

Reuse the authority evaluator and class parser used by founder-question parking. Keep persisted notice and approval records unchanged, and update coordinator call sites to pass the underlying class.
