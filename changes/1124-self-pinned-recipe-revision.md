# feat(visual): resolve self-pinned recipe revisions

## What changed

Scenarios may use `recipe.revision: "declaration"`. Acceptance-only PRs check the recipe at their head; trusted replay resolves the declaration's last change at the pinned default-branch commit before validation and identity calculation. Pair refuses replay when the self-pin has not been resolved.

## Why

A squash commit cannot be named before merge. This lets one acceptance-only PR add a check and its scenario without a second PR to pin the merged recipe.

## Decisions

History reads are aliased and chunked through the existing GitHub transport. A declaration edit re-pins the recipe; unrelated default-branch commits do not. Default-branch validation uses historical resolution so its review identity matches replay.
