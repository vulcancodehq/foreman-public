# feat(coordinator): infer the repository and checkout from the working directory

## What changed

Added a read-only `foreman context` command and made the coordinator skill resolve its repository and checkout before starting. The skill accepts explicit flags and the legacy positional form.

## Why

The founder normally starts the coordinator inside the target checkout, so repeating its repository and path on every invocation adds unnecessary work.

## Decisions

The default checkout is the main worktree, and the repository comes from its GitHub `origin`. Explicit checkout paths keep linked worktrees as given.
