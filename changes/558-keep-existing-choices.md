# feat(refine): preserve existing choice bullets on apply

## What changed

Refine apply refuses drafts that omit or reword live Choices made bullets unless they explicitly record each dropped choice and a reason. Human and JSON previews list kept, dropped and new choices. The drafting prompt and command reference document the format.

## Why

Recorded constraints and filing choices must survive refinement without repeated manual restoration.
