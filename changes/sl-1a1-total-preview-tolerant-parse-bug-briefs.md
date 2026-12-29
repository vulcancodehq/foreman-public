# feat(refine): accumulate daemon preview findings, tolerate Markdown wrappers, and scaffold Bug briefs

## What changed

- `refine --apply` reports all independent structural, visual, coverage, contradiction, amendment and lint defects in one pass. Lint warnings appear in `warnings`.
- Every `refine.apply` request that reaches a configured repository logs `foremand::refine` telemetry with `parse_failed`, also when it fails.
- Drafts can wrap labels and lane paths in `**`, `__` or backticks, put `Refinement path:` anywhere in Choices made, and use any list marker for Visual scenarios.
- Unchanged copies of read-only sections are ignored. Edited copies are refused.
- `foreman-coordinatord` reads a wrapped `Investigation:` question as an investigation.
- Refinement briefs carry the issue type, recorded choices and Done-when count, and their draft template is filled from the issue.

## Why

Drafts needed several correction rounds because each preview stopped at its first defect and refused harmless Markdown formatting.

## Decisions

- Apply removes the marks when it reads the draft, so the stored issue body keeps the plain labels that lint, amendment authority checks and lanes match.
- Blank template rows stay refused until the drafter fills them.
