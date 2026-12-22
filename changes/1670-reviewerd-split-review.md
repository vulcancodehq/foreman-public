# feat(reviewerd): split the first review of a large or complex PR

## What changed

`foreman-reviewerd` reads `review_mode` (`single`, `split` or `auto`, default `single`) and `split_min_lines` (default null) from root-owned `/etc/pair/reviewerd.json` only. The first review of the whole PR in a loop selects its mode: `single` and `split` force it; under `auto`, a human `complexity: high` or `complexity: xhigh` label splits it, `complexity: low` or `complexity: medium` keeps it single, a docs-only PR stays single, and otherwise the PR splits when its additions plus deletions reach `split_min_lines`. Later rounds and follow-up, CI-fix, rebase and discussion jobs run single.

A split review runs correctness, security and compatibility reviewers on the same head in parallel, each in its own copy-on-write workspace, then a verifier only when they report candidate findings. The PR gets one review whose verdict follows the findings' severities. Cancelling the job stops every session.

The review-mode line names the mode and its reason, such as `Review mode: split (900 changed lines, threshold 600).` or `Review mode: split (human complexity: high label).` `pair result --json` shows `review_mode` and, for a split review, the verifier's `verification` of each candidate.

## Why

The founder's Pair config sets `review_mode: auto` and `split_min_lines: 600`, but the Rust reviewer reviewed every PR with one reviewer and no longer said why (#1670).

## Decisions

- Labels come from the PR read that starts the review. The docs-only rule has Git match every changed path against it, so neither the reviewer's diff nor the number of changed files limits it.
- A whole review now needs Git's count of its changed lines; a failure to count fails the job instead of dropping the line.
- A review records its mode in its job before any session starts. When the PR's latest review went stale, its next review with the same scope keeps that mode and reason, as the TypeScript reviewer did, even when a `new_loop` retry starts another loop. `new_loop` refuses a `loop_id`, so a new loop always selects afresh.
- The verifier answers the rubric's object plus `verification`. Its verdict is ignored, as a single reviewer's is, and its session becomes the round's, so a discussion resumes it.
- The summary starts by naming a concern reviewer that failed, so shortening it for GitHub cannot drop the note. The job fails only when all three fail or the verifier does. Neither the review nor the job's error shows a reviewer's error message, which can quote the backend's stderr: a failed job gives only the error codes.
- The three concern reviewers run under the job's one concurrency permit.
