# refactor(foremand): unify tracker ingress and split repository operations

## What changed

Webhook and catch-up sync share pull request transitions and compare configured verification gates against the current head. Both deduplicate `CheckFailed` against check names already failing on that head. Required checks can pass in the same update that an optional check fails. Base-branch retargets invalidate mergeability even when the new branch points to the same commit.

Repository queries, activity, handover, initialization and project sync have separate RPC modules. The status and bootstrap schemas now accept the sidecar probe arrays those commands return.

## Why

One set of transitions keeps webhook delivery and catch-up polling consistent. Issue sync also skips a full table scan that only preserved an unused cache field.

## Decisions

Ingress tracks observed base branch names in memory for the life of the daemon. A changed base SHA invalidates mergeability when the previous branch name is unknown.
