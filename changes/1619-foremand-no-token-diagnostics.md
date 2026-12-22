# fix(foremand): surface missing GitHub sync token in doctor and repository-level goal errors

## What changed

`foremand` warns at startup when it has no GitHub sync client. `foreman status --json` exposes `github_sync_configured`, and `foreman doctor` fails `github_sync` with token setup instructions. When all issues lack relation data, goal errors identify the repository.

## Why

Webhooks could populate part of the tracker while sync was disabled. A scoped goal then blamed the first issue in the snapshot, even when it was unrelated to the requested epic.

## Decisions

Keep webhook handling and lane supervision running. Doctor reuses the status response and warns when an older daemon omits the optional field. Partially incomplete snapshots retain the issue-specific error.
