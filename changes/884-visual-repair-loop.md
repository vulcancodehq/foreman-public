# feat(pair): recheck visual findings after bounded repairs

## What changed

Add standalone qa-repair start, submit, status, resume, cancel and validate commands, a versioned private journal and a structured implementer handoff. Submitted commits receive independent replay and assessment, with evidence-bound resolutions and durable time, action and round budgets.

## Why

Visual repairs need independent verification for every changed commit while retaining unresolved findings and previous evidence across interruption and cancellation.

## Decisions

Use an explicitly supplied linked disposable worktree and the existing sibling executable interfaces. Keep mechanical ownership and budget transitions in Pair, with no GitHub publication or implementer launch.
