# fix(supervision): re-evaluate post-approval auto-arm when reviews clear changes_requested

## What changed

When an approval or dismissal clears the last active request for changes, Foreman re-evaluates auto-merge and lane parking if Pair review passed on the current head and no required check is failing.

## Why

GitHub can deliver the successful Pair review check before the review that clears the request for changes. The lane now progresses in either delivery order.

## Decisions

`apply_live_pull` clears cached checks when a live tracker update reports a different PR head.
