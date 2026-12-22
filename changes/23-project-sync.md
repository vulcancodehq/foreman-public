# feat(supervision): add foreman project-sync

## What changed

Added a project board projection command, pure status planner, paginated Projects v2 reader, mutation helpers, offline tests and command guide.

## Why

The board can now show Foreman's derived issue state while GitHub issues and the local lane ledger remain the inputs.

## Decisions

Status is written for each planned item on every run. Archived items and open issues without derived state are skipped. A saved snapshot is accepted only for a dry run.
