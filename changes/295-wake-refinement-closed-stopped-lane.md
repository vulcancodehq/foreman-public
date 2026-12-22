# fix(watch): wake idle refinement when a closed issue releases the last stopped lane

## What changed

Watch releases stopped lanes on closed issues from its occupied set after refreshing the snapshot. Releasing the last stopped lane wakes idle refinement once when refinable work exists, including an unchanged set. Quiet polls reuse the refreshed snapshot.

## Why

The planner already frees these slots, but watch kept suppressing refinement until another event or coordinator restart. Open stopped lanes retain their slots, live running lanes retain their existing handling, and watch leaves ledger records unchanged.
