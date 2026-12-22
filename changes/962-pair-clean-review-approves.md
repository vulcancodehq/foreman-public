# fix(pair): preserve reviewer approval after comment reviews

## What changed

The Visual QA gate and `status-qa` ignore reviewer App COMMENTED reviews when selecting its latest approval state across all heads. Dismissals, change requests and approvals on another head still block. The QA App keeps its latest non-pending review rule.

Pair posts APPROVE for a bot-mode comment verdict without findings, while retaining the recorded verdict and existing loop and landing decisions.

## Why

The gate fix repairs the sequence seen on #934, where a review-thread reply superseded a current-head approval. The clean-round APPROVE event follows the founder's policy in #962 D1, narrowed to the reviewer App by D2.
