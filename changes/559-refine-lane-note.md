# feat(refine): include repository lane notes in drafting briefs

## What changed

Refinement briefs include the optional repository lane note from the reported default branch SHA, with a dedicated heading and an optional JSON field. Missing or blank notes leave output unchanged. Refusals and writing modes do not read the note.

## Why

Drafters need the same repository conventions that implementing lanes receive, so evidence plans use the right package commands and checkout preparation.
