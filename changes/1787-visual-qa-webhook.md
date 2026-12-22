# fix(qa): publish the non-UI Visual QA gate on PR webhooks

## What changed

Foreman classifies changed PR files against default-branch Visual QA policy and asks the QA daemon to publish the non-UI gate. Pair uses the verified Reviewer App check to report code review status when the caller provides no job.

## Why

Non-UI PRs could remain blocked by a missing Visual QA check, and Pair could report missing code review even after the reviewer check passed.

## Decisions

The fast path requires a complete file listing and a commit-pinned comparison for a default-branch PR. It checks both paths of a rename. The Foreman, Reviewer and QA Apps retain separate check ownership, including retirement of stale automatic passes by the QA App.
