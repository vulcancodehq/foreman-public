# refactor(test): use declared git state for verify decisions

## What changed

Run verification decision cases against a state-backed fake of the existing git seam. Keep real git for worktree, branch, status, object and fast-forward effects, and retain all existing outcome assertions. Cover dry-run cleanup with both fixtures.

## Why

Repeated repository setup and git queries dominated verification tests. Decision cases need declared repository state while integration cases still exercise git and the filesystem.

## Decisions

Share ledger and GitHub fixture data across both modes. Parse git arguments into typed queries, preserve git's output formats and reject unsupported queries. Assert fake cleanup against state instead of disk.
