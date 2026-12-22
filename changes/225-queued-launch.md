# feat(lanes): start a queued launch within one watch poll of its blocker's merge

## What changed

Launch can queue a reviewed dependent issue and cancel it. Watch can fire queued launches after a blocker's merged PR, fresh admission, main CI and reviewed-context checks. Lanes and status show the queue.

## Why

A dependent lane can start on the merge poll without waiting for another coordinator turn.

## Decisions

Queue records retain the coordinator's reviewed running lanes and open PRs. A later lane or unrelated PR holds the queue for another review.
