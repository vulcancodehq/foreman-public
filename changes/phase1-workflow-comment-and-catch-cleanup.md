# chore(workflow): enforce receipt segment validation and clean comments

## What changed

Publish Backlog validates the repository and batch key when building the default receipt directory. Workflow names the snapshot blocker check and uses explicit results for fixture cleanup and readiness polling.

## Why

Validation at construction prevents malformed repository or batch fields from determining the receipt path.
