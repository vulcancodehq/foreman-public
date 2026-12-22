# fix(coordinator): use write-capable Antigravity subagent for refinement drafters

## What changed

Antigravity refinement drafters use the write-capable `self` subagent to write the assigned draft file and return its path and a short summary. Draft verifiers use the read-only `research` subagent.

## Why

Writing the draft directly to disk keeps the full Markdown out of the coordinator's context.
