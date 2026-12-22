# fix(pair): bound GitHub requests while lanes wait

## What changed

Landing, pending-QA merge planning and CI discovery share a GraphQL poll with adaptive 10-to-30-second intervals. Quiet polls make one request, slow evidence refreshes on observed changes, and repositories without a QA role skip QA reads. Review waits retry unpublished check updates at most every 30 seconds per process.

## Why

Concurrent lanes share a GitHub App budget. Re-reading unchanged landing evidence every ten seconds drained that budget while PRs waited to merge.

## Decisions

Preserve landing outcomes, exit codes, JSON fields and merge authority. Add `merge-plan --wait-qa` and `wait-checks` to enforce neighbouring wait intervals. Keep all reuse in memory within one command.
