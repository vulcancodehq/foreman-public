# feat(qa): isolate visual assessment and publication identity

## What changed

Add optional QA account launcher delegation, a protected assessment entry, repository-scoped broker QA tokens, assessment identity provenance and doctor probes. Preserve direct assessment and existing configuration when QA is absent.

## Why

Visual QA needs its own trusted role and App identity, independent of implementation and code review. Model tools and application execution must receive no GitHub publication credentials.

## Decisions

Delegate bounded evidence rather than executable paths; store reports privately in the QA account. Live accounts, Apps, helper installation and the real sudo caller-refusal check remain founder provisioning in #894. Application execution stays in the diagnostic boundary; publication is separate work.
