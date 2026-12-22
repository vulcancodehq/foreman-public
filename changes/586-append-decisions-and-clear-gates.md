# feat(issue-write): append decisions and guard decision gates

## What changed

Issue-write appends identified decisions and questions with idempotent retries, migrates legacy question headings, and guards decision-gate removal. Coordinator instructions use the new modes.

## Why

Recording a ruling should preserve the rest of the issue and refuse stale bodies. Gate removal should use the current question state.
