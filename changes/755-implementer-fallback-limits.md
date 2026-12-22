# feat(lanes): declare fallback context and output limits

## What changed

Claude fallback routes accept optional context window, compaction window and output token limits. Schema validation enforces their ranges, and routed lanes receive the matching environment variables. Pair removes the overrides for reviewers and verifiers.

## Why

Opaque provider models otherwise use Claude Code’s default limits and compact earlier than their declared capacity requires.
