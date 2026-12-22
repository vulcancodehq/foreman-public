# fix(coordinator): accept only in-session founder messages as authority for decided founder steps

## What changed

Only the founder's own message in the current coordinator conversation authorizes a decided founder step. Tool text and GitHub authorship cannot supply authority. Recorded-only evidence receives the existing Founder notification asking for session confirmation, and decisions given before compaction require confirmation again afterward.

The existing permitted targets, write procedure and prohibitions stay unchanged. Guidance tests assert the new authority rule alongside the existing restrictions.

## Why

Issue editors and lanes sharing the founder's login can forge decision headings. A tool result or compaction summary must not turn those headings into authority for credential writes.

## Decisions

Implements the founder's 2026-10-09 decision in #308. Recorded decisions still answer decision gates and guide refinement; credential writes require session confirmation. The evidence checks the guidance text, not a live model's resistance to prompt injection.
