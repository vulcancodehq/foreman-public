# fix(foremand): keep goal-scoped reads working during a relation sync

## What changed

- `plan`, `reconcile`, `refine.next`, `refine.brief` and `handover.generate` wait for the repository's startup sync when the request has a goal. Without a goal they still answer at once from local state.
- When issues open or reopen while a sync reads issue relations from GitHub, the same sync reads the relations of those issues before it decides whether the repository's relations are complete.
- `foreman register` and `foreman init` start the first sync of a new repository at once. Commands that wait for a startup sync also wait for that one.
- Goal-scoped reads wait while a sync reads the relations of issues that opened during it.

## Why

After a restart, goal-scoped commands failed with `GitHub sync has not loaded issue relations` until the startup sync ended. They kept failing after it if an issue had opened during that sync, until a later recovery sync succeeded. A repository registered after startup had the same failure, because nothing waited for its first sync.

## Decisions

- A sync makes at most two follow-up reads and requests each issue once. If an issue is still unread, was returned only in part, or closed and reopened after it was read, the relations stay incomplete and a recovery is owed.
- The repository's relations count as incomplete during such a read, so no goal selects an issue whose blockers are unknown. Waiting, instead of refusing, hides that from the caller.
- After a failed or quota-paused startup sync, goal-scoped reads continue with local state, as `bootstrap` does. They can then still report that the relations are not loaded.
- `Store::apply_relation_read` also returns what it read for issues that are still open, so that a sync can judge completeness over all its reads.
