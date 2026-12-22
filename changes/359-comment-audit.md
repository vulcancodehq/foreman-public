# feat(workflow): audit repository comments with bounded parallel readers

## What changed

Add the standalone audit-comments skill with revision-pinned slice planning, coverage gaps, protected-comment classification and a prioritized cleanup plan. Expose audit in the entry catalogue and add mixed-language helper fixtures and bounded behavioral scenarios.

## Why

Requested comment cleanup needs evidence about reader benefit and refactors before editing. Missing readers and uncertain rationale must remain visible.

## Decisions

Use original wording informed by pinned MIT pstack material. Audit never edits code or files a backlog. Simulated scenarios establish helper plumbing and grading; live model judgment requires an explicit evaluation.
