# feat(doctor): check a repository's setup and list the human steps

## What changed

Added a read-only doctor command that checks machine tools, App identity, checkout origin and repository prerequisites, with ordered human and JSON reports.

## Why

Operators can see every setup problem and who can fix it before running foreman.

## Decisions

Doctor reuses repository lint findings for setup checks and treats unknown checks as blocking readiness.
