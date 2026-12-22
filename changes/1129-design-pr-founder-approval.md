# feat(design): reserve design PR approval for the founder

## What changed

Design issues withhold delegated acceptance and skip rearming, even when a live acceptance-change grant covers them. Status and handover list open design PRs after Pair approves the current head, identifying the product issue they unblock.

## Why

Approving a new reference design is a product decision for the founder. Existing grants for acceptance upkeep must not approve designs automatically, and ready designs need to be visible to the founder.

## Decisions

Recognise the validated design marker without requiring type or labels, so missing metadata retains the founder gate. Filter handover design rows by the product’s effective goal. Merged-lane verification retains its existing path.
