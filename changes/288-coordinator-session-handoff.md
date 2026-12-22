# docs(coordinator): investigate automatic coordinator session handoff

## What changed

Added a design note comparing compaction, threshold hooks and an external supervisor, with access-dated primary sources for Claude Code and Codex. It defines a safe handoff boundary, watch ownership requirements, rule changes, cost limits and proposed follow-ups.

## Why

Long-running coordinator sessions accumulate context. The founder wants to know whether automatic handoffs can reduce usage while preserving interactive supervision and in-flight work.

## Decisions

The note recommends investigating native compaction with a bounded recovery prompt first. It remains a draft for discussion; no hooks, settings, supervisor, skill or CLI behavior change, and no follow-up issues are filed.
