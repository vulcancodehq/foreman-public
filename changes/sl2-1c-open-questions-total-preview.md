# fix(refine): keep unresolved questions as findings in offline validation and daemon preview

## What changed

An unresolved question in a refinement draft, under `## Open questions` or as an undecided `### Decision needed` heading, is now a finding instead of a parse error. `refine validate-draft` and the `refine apply` preview report it together with the structural, lane path, choice, coverage and lint findings. The preview returns the issue revision and records `draft_findings` or `draft_gaps` instead of `draft_malformed`.

`refine apply` still refuses to write, and `refine patch-draft` still leaves the draft file unchanged, while a question is unresolved. Drafts with malformed sections, headings or fences remain parse failures and also keep the question finding.

## Why

One open question stopped the first preview before every other check, so the remaining defects appeared only on a later attempt and the attempt was counted as malformed.
