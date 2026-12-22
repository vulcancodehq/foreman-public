# fix(refine): catch visual draft mistakes and preserve distinct decisions

## What changed

Refine apply refuses visual declarations without UI touches, mixed acceptance and code touches, and misplaced Choices markers after dated decisions. Decision dedupe now compares complete normalized headings, preserving distinct summaries and keeping identified decision matching.

## Why

Drafts should expose visual-gate mistakes and misplaced Choices during refinement. Unrelated decisions on the same date by the same author must not be silently dropped.

## Decisions

Reuse the visual classifier’s acceptance inputs and non-exempt recipe matching. Refuse misplaced bullets rather than silently moving decision text. Keep existing issue decisions unchanged.
