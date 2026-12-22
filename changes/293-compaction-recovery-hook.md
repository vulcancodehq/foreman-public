# feat(coordinator): recover the coordinator after compaction with an opt-in SessionStart hook

## What changed

Added a read-only recovery-prompt command, packaged Claude Code session settings and a coordinator recovery playbook. Failed reads produce no partial prompt.

## Why

An opted-in coordinator can reconcile after compaction without the founder invoking startup again. Recovery voids old dry runs and drafts, preserves watch restart gates and refuses duplicate live checks.
