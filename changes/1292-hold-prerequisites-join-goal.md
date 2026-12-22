# fix(planner): include held prerequisites in selected goals

## What changed

Coordinator holds add linked local prerequisites and their dependencies to selected goals. Issue creation can hold its target in the same recoverable command. Reconcile surfaces unheld blockers outside a goal for a coordinator ruling.

Merged PR fallback evidence now respects closing references, preventing design PRs from completing the product lane they name in their branch. Resume and notify apply that same rule to their candidate PRs, so an unrelated merged design PR cannot block a handed-back product lane.

## Why

Goal-scoped sessions could stall after filing prerequisites, and a merged design PR could incorrectly mark a handed-back product lane merged.

## Decisions

Native links alone do not widen issue goals. Explicit exclusions still win. PRs with no closing references keep the existing branch fallback. Existing incorrect ledger records are not repaired.
