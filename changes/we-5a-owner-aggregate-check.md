# feat(reviewerd): unify aggregate Pair review check ownership and multi-track budgets

## What changed

- `foreman-reviewerd` keeps one `Pair review` check run for each PR head. It succeeds only when every required reviewer approved the head with its current merge base, and it stays open or fails otherwise.
- `pair merge-plan` follows the same decision. It also refuses while GitHub has not accepted the latest check update, and after the review policy changed. Heads reviewed by a single reviewer before this change stay readable.
- A daemon restart publishes the checks that lag behind their reviews.
- The optional `pr_track_job_allowance` in `/etc/pair/reviewerd.json` caps the reviews and discussions of each reviewer on one pull request. `pr_job_allowance` still caps all of them together.

## Why

The check followed the primary reviewer alone, so it could succeed while another required reviewer was still running, had failed or had requested changes. One shared allowance also let one reviewer use up the jobs of another.

## Decisions

- Cancelled and stale reviews now conclude the check as `failure` instead of `cancelled`.
- A review whose check update GitHub refuses ends as completed. Its approval cannot be merged until the check shows it.
- A new review of an approved head puts the check back to `in_progress`. GitHub does not reopen a completed check run, so the daemon then opens a new run and continues on it.
- GitHub follows the newest check run of a commit. When a PR is retargeted, a review of the new comparison therefore takes the check over from the earlier one. If the PR returns to an approved comparison, the approval cannot be merged until a review or a daemon restart publishes it again.
- When the policy changes, jobs that were already active on the PR count if they match the new policy. Otherwise the first review after a role change would be ignored.
