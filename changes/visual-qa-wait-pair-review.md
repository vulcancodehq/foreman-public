# fix(qa): wait for Pair review approval before dispatching PR Visual QA

## What changed

Foreman publishes `Visual QA classification` on PR updates and starts UI assessments after `Pair review` succeeds on the current head. Before dispatch, Foreman refreshes the attestation if edits to the PR's closing issues changed the scenario obligations. Non-UI classifications still publish `Visual QA` immediately.

## Why

Starting an assessment during code review could hold the acceptance gate prematurely and leave a stale assessment for the approved head.

## Decisions

Foreman requires a completed success from the configured Reviewer App's latest `Pair review` check run for that head. Approval also refreshes existing `Visual QA` gates held for review.
