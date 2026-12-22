# feat(coordinator): configurable model and effort for refinement drafters

## What changed

Read optional founder-local coordinator.json settings for each host’s refinement model and effort. Context exposes the resolved settings and doctor validates them. Coordinator instructions pass those settings to drafters and always start Codex drafters without inherited history.

## Why

Founders can control refinement spending independently of their coordinator session while keeping coordinator review of every draft.
