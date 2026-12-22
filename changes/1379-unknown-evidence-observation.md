# fix(pair): keep unknown QA evidence citations as non-blocking notes

## What changed

Reviewer discrepancies reaching the unknown or non-image evidence check become non-blocking observations without limitations. Complete declared-detail coverage can pass and publish with the observation listed as a warning note.

## Why

An extra unverifiable citation left otherwise covered screens undecided. Earlier verification failures, invalid actual regions, validated discrepancies and coverage requirements retain their existing behavior. Legacy stored failed-check values remain valid and blocking.
