# feat(planner): include open local prerequisites in goal-scoped plans

## What changed

Goals selected under an epic include open local prerequisites with native dependency paths. Plans, progress and scoped lifecycle operations share this effective scope while reporting selected targets separately. Explicit exclusions remain blockers, and incomplete dependency reads refuse expansion.

## Why

Supporting work outside an epic must be actionable without changing the founder-selected outcome or rewriting hierarchy.
