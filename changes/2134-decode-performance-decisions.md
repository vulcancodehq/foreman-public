# fix(reviewerd): decode full performance decisions in merge plans

## What changed

`reviewer.merge_plan` decodes the performance decisions that `foremand` publishes, including each obligation's workload, budget and observations. A passing decision can now arm a merge. Decisions that are malformed, for another head, from another issuer, superseded or not passing still block it.

## Why

`foreman-reviewerd` accepted only a `verdict` on each obligation and rejected every other field, so every real decision with an obligation was reported as `decision-unreadable`.

## Decisions

- `foreman-reviewerd` uses the `foreman-protocol` decision types instead of its own copies, so the producer and the reader share one shape.
- A published decision must match the contract schema before it is decoded, so one with missing required fields is unreadable and blocks.
- Locally stored obligations in the old shape are unreadable and block. No real decision could have been stored in that shape.
