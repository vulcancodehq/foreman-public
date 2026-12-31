# feat(reviewerd): run split reviews with two concerns and refuse empty non-approving answers

## What changed

A split review runs a correctness reviewer, which now also covers security, credential and isolation invariants, and a compatibility reviewer. The verifier still checks their candidates, and must show for each `medium` finding it keeps that production can reach the state and that the consequence lasts.

A single review or a concern reviewer that returns no findings and no resolutions without approving fails the job with `incomplete_review`. Under `review_mode: auto`, a `new-loop` review runs single.

## Why

The separate security reviewer refused most split reviews, and the daemon ignored the refused verdict, so unreviewed code could be approved.

## Decisions

A forced `review_mode: split` gets a new policy revision, because the revision covers the concerns that an approval requires. `auto` and `single` keep theirs. Stored `security.*` candidate IDs stay readable.
