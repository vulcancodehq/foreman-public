# feat(filing): route groomed work to Epic filing

## What changed

Add the explicit `file` route and packaged `foreman-file` skill. It files an Epic with native sub-issues, named dependencies, constrained agent leaves and a separate human verification leaf. Managed Epic creation uses a separate founder-request request variant with label and relation refusals; existing create callers still refuse Epics.

## Why

Groomed multi-issue work on an existing repository needed a checked filing path that preserves production constraints, failure semantics, sibling interactions and verified premises.

## Decisions

Follow #1482 D1 to allow one Epic with groomed leaves at the founder's request while keeping raw idea breakdown outside Foreman. Single-issue filing is unchanged. File requires a matching checkout and managed config.
