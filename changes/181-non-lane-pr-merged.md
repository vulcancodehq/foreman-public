# fix(coordinator): say what to do for a merged PR without a lane

## What changed

The `pr-merged` wake action now says to run `verify` for merged PRs that no ledger lane opened, then consider launch. The event-table test checks this wording.

## Why

The coordinator needs an explicit action for founder or coordinator PRs without a Foreman lane.

## Decisions

Keep the existing `verify` behavior and use the same verification path for every merged PR. Describe its possible local cleanup accurately, even when it leaves the ledger unchanged.
