# feat(lanes): resume stuck lanes in the same Codex thread

## What changed

Add `foreman resume` with lane evidence, guarded process stopping, attempt archiving and a detached Codex resume. Document the coordinator's recovery ladder.

## Why

Stuck lanes need a correction in their existing thread before a fresh launch or human escalation.

## Decisions

Keep the three-attempt limit fixed. Preserve the previous result and report in archived attempt files so watchers read only the current attempt.
