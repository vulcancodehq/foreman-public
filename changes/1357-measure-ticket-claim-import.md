# feat(measure): bind performance observations to claimed tickets

## What changed

Add `measure ticket`, `measure claim` and `measure import` with grant checks, exact-head reviewer digest binding, budget equality, bounded cohorts and idempotent local evidence. Publish observation format 1 and its command-result schemas. Retain private evidence locally for seven days.

## Why

Performance evidence needs a verifiable connection to its reviewed workload and an authorized read. A pass line in a pull request cannot establish that connection.

## Decisions

The coordinator starts the repository's measure command; Foreman launches only credential-free capture. Candidate tickets refuse until Pair publishes the trusted digest marker. Confirmation budgets come from the merge commit. Judging, publication and verification issue lifecycle remain separate.
