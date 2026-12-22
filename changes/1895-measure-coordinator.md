# feat(coordinator): measure context from Claude Code transcripts

## What changed

`pnpm measure:coordinator` reports host baseline, startup and per-issue refinement token counts, plus coordinator reference reads outside the startup set. It reports invalid transcript lines before emitting totals.

## Why

Coordinator context checks can use the same measurement across changes without recalculating it by hand or sharing the transcript.

## Decisions

Each API call contributes its own output to its step. The script allocates intervening context growth by the byte length of each arriving JSONL record and divides shared refinement costs evenly among the pass issues.
