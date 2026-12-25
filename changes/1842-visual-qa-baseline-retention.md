# feat(qa): add bounded retention and pruning for Visual QA baselines

## What changed

After each successful pull request assessment, `foreman-qad` prunes that repository's superseded Visual QA baselines. For each screen and viewport it keeps a base commit's baseline while it is among the 8 most recently used and was used within the last 30 days. It always keeps the current default-branch head and the base commits of running assessments. Serving a cached baseline now refreshes its `created_at`.

## Why

Every new base commit added a PNG and a `qa_baselines` row for each screen and viewport, and nothing removed them.

## Decisions

Pruning removes files first, through directories opened without following symlinks, then deletes their rows in one transaction. A failed removal keeps the rows for the next pass. A row written or served since the pass read it is kept. If GitHub cannot name the default-branch head, the pass deletes nothing. Pruning failures are logged and never change an assessment's result.
