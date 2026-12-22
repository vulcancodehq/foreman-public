# feat(findings): collect non-blocking observations in handover

## What changed

Lanes report optional findings in their result. Foreman persists them locally and shows lane and coordinator observations in handover, scoped to the effective goal. The new finding command appends coordinator observations. Issue creation requires an explicit filing basis.

## Why

Non-blocking observations should be available for founder selection without growing the issue backlog automatically.

## Decisions

Keep existing results and ledgers readable. Invalid findings produce a disagreement without losing the lane outcome. Findings remain local and are not pruned.
