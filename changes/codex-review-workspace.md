# fix(reviewerd): run Codex reviews in isolated snapshots without Git metadata

## What changed

Codex reviews and resumed discussions run in the current job's snapshot with the read-only sandbox enabled.

## Why

Codex rejected snapshots without Git metadata before the review could start. Resuming a discussion also passed a flag in the wrong position and could reuse a workspace that had already been removed.
