# feat(coordinator): write tracker issues through the Foreman App

## What changed

Added `foreman issue-write` for coordinator body, gate, relation and issue creation writes. The coordinator skill now uses it for every direct tracker write.

## Why

Coordinator tracker activity should be attributed to the Foreman App instead of the founder's GitHub login.

## Decisions

The command uses one edit or create mode, validates labels locally, and reads the repository config before creation.
