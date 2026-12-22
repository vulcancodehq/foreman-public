# feat(reviewerd): publish the Pair review check lifecycle

## What changed

Primary review jobs publish an in-progress GitHub check on the reviewed commit and retain its ID through completion. Results, failures, cancellations and stale comparisons update that check. Startup recovery attempts to close checks from interrupted jobs.

## Why

Pull requests show when a review is running and how it ended.

## Decisions

GitHub reserves the stale conclusion, so stale review jobs publish a cancelled conclusion with the stale reason.
