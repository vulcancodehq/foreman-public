# feat(planner): constrain runs to composable frozen goals

## What changed

`run` and read-only `plan` accept issue type, priority, label, milestone, explicit issue and recursive hierarchy selectors, or a version 1 JSON AND/OR/NOT expression. A live run freezes the starting issue IDs, enforces them through fresh planning, refinement, launch and recovery, and reports completed, waiting or unresolved work. Briefs, status and recorded plans expose goal evidence.

## Why

Operators can work through a chosen part of the existing GitHub backlog without absorbing new matches, silently admitting external dependencies or treating blocked work as finished.

## Decisions

Repository contract version 1 stays unchanged. Selection is an invocation constraint; private intent records hold the normalized goal and target IDs. Full repository state remains available for ordering, admission and safety supervision. Hierarchy reads fail clearly on missing, cyclic, inconsistent or truncated information. Existing brief/journal fields remain compatible; goal data is optional.
