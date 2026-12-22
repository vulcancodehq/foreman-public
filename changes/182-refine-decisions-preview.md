# fix(refine): say where apply writes a draft's Decisions

## What changed

The human `refine --apply` preview now says that it omits the draft's `## Decisions` heading and appends its dated subsections to `## Choices made`. The coordinator skill describes the same placement.

## Why

The old preview named `## Decisions` as a change without explaining where those subsections appeared in the written issue body.
