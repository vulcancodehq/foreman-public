# feat(refine): track coordinator-owned coverage after merge

## What changed

Coverage maps accept `post-merge: coordinator D<n>: <owed work>` when the live Decision is an active, receipted scope amendment of that item. Status lists unresolved coordinator work on closed issues in optional `coordinator_owed` output, until a later coordinator outcome Decision records the result.

## Why

Work moved to the coordinator after merge needs an honest coverage row and a deterministic read that keeps it visible.

## Decisions

Reuse the amendment detector and receipt parser. Search closed issues as candidates, then parse their coverage maps. Failed or incomplete searches report unavailable rather than a partial list; resolved issues still count towards GitHub's 1000-result cap.
