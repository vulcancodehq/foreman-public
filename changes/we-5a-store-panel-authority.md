# feat(reviewerd): persist required panel tracks and aggregate authority state

## What changed

- `foreman-reviewerd` can store the reviewers that one head and merge base of a PR requires, the revision of that policy, the `Pair review` check run it owns, and the state last computed and last published (`review_panel_heads`, migration `0105`).
- A pure evaluator turns the status of every required reviewer into one decision. Only an approval from all of them approves. A failed or comment-only review fails closed, and an empty panel does too.
- Nothing calls these operations yet, so reviews, checks and merge plans behave as before.

## Why

The `Pair review` check follows the primary reviewer alone, so it can succeed while another required reviewer is still running or has failed. This change adds the shared state first; publication, discussion, `merge-plan` and restart recovery will use it in the next PR.

## Decisions

- The newest job of a reviewer decides its status. A failed, cancelled or stale job after an approval fails the panel closed until a newer job settles it.
- An approval counts only with evidence, also when a discussion settled the review: the review job completed, the recorded harness, model and effort are the required ones, the job and its round name this head and merge base, and no finding asks for changes. If the policy always splits, that review or an earlier completed one of its loop must have run split.
- A changed policy restarts the panel, and only jobs admitted after the change count. The check run is kept, so one head and merge base never get a second one.
- Every change of the policy or the state raises a revision. A publication is recorded only for the exact revision and check run it was made for, so a state that changes back is published again.
