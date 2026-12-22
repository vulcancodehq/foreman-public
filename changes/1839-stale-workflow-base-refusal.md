# fix(pair): diagnose stale workflow bases on first push

## What changed

Pair reports `stale_workflow_base` when GitHub refuses first-push branch creation and the lane's base has a different workflow tree from the default branch. The diagnostic tells the implementer which branch to rebase onto before retrying.

## Why

Workflow changes on the default branch can turn an older lane's first push into a generic GitHub permission error even when the lane changed no workflows.

## Decisions

Pair reads the workflow tree IDs only after a permission refusal. An unreadable or equal comparison returns the original refusal.
