# fix(verify): classify release from the repository's release source

## What changed

`foreman verify` now derives the repository's release source with the same detector `foreman status` and `foreman reconcile` use. A release check detected from the default branch's workflows is classified instead of leaving `release` as `not configured`. A repository with an explicit `release` key keeps its current behaviour. When the workflow read fails, verify leaves `release` as `not configured` and adds a `release source unknown` notice carrying the read error.

## Why

Verify built its health policy without a release source, while reconcile passed the status release source. A failing workflow-detected release was therefore invisible to the post-merge check on repositories that declare no explicit `release` key.
