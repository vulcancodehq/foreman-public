# test(macos-e2e): cover pr-only, spoofing, clean-merge, and split-review refusals

## What changed

- The loopback lifecycle scenario runs a lane while `foreman-relayd` and `foremand` are PR-only. The relay refuses `gh pr merge` and `enablePullRequestAutoMerge`, and `foremand` refuses `foreman rearm`. The relay refuses `markPullRequestReadyForReview` in both modes.
- A routed lane's capability cannot open, create or push the branch of the primary lane's issue. No refused request reaches GitHub.
- A passing `Pair review` check of another App arms nothing. The only arming follows the reviewer's own check.
- `foreman rearm` refuses to merge a head that GitHub calls clean while a check from `required_checks` is missing.
- A split review with one failed concern fails its check and arms nothing. The lane merges after the review of its next head passes.

## Why

These refusals cross separate accounts and daemons, which the Rust tests replace with fakes.

## Decisions

- The loopback reviewer runs with `review_mode: auto`, so that a `complexity: high` label splits one review without a restart.
