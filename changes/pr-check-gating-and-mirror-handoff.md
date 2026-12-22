# feat(supervision): publish local pr_check GitHub Check Runs and automate diagd mirror handoff

## What changed

Foreman publishes in-progress check runs for configured local PR checks and completes them after verified execution, workspace reclamation and live PR revalidation. It grants the diagnostic account read-only mirror access and transfers missing commits when the diagnostic daemon uses a separate root.

Verified signal exits conclude as failure, and verified validation timeouts conclude as timed out. Publication retries use persisted exponential backoff.

## Why

Repositories can use the Foreman App's result as a required PR check while keeping GitHub credentials out of the diagnostic account.

## Decisions

Verified results stay in the local PR check history until publication succeeds. The daemon reuses the check run and retries publication without repeating validation.
