# feat(init): write .pair.json and check pair's config agrees

## What changed

Init writes the repository's Pair auto-merge and review identity settings to `.pair.json`. Doctor checks Pair's effective values and whether the local file is committed.

## Why

Implementer lanes need Pair's merge method and review identity to agree with foreman so reviews and auto-merge work reliably.

## Decisions

Foreman resolves only `auto_merge` and `post_as`; Pair continues to own reviewer model, effort, and harness.
