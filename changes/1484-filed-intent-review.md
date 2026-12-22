# feat(pair): review filed intent and route divergence to the coordinator

## What changed

Pair gives reviewers the filed Goal and Done when and the parent epic's Goal. Divergence findings have their own category, fail the review gate, and hand the lane back for a coordinator amendment decision.

## Why

Refined Choices can narrow an issue's filed purpose while code faithfully implements that refinement. Reviewing both versions makes that divergence visible before merge.

## Decisions

Keep correctness review unchanged and default older findings to defects. Unavailable edit history is explicit in the posted context summary. Cross-repository replay remains a coordinator post-merge check.
