# feat(contract): support lanes.soft_doc_touches in lint and planner

## What changed

Repositories can opt additive Markdown paths, globs and sections into `lanes.soft_doc_touches`. Foreman can admit lanes in parallel when their only overlap is covered documentation and ignores covered entries when a base comparison checks the lane's freshness.

## Why

Sibling leaves with disjoint code changes can contribute to the same reference table or list in parallel. Git still detects merge conflicts on shared lines.

## Decisions

An anchored selector covers only its named section. Lint rejects overlap with hotspots or serial resource paths and requires disjoint literal directories or suffixes when comparing two globs.
