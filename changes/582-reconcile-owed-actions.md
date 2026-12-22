# feat(coordinator): report owed actions with reconcile

## What changed

Added read-only `foreman reconcile` with ordered commands, shell-safe arguments and judgement playbooks. The coordinator consumes that result once per wake instead of re-deriving routing from event rows.

## Why

Mechanical routing belongs in shared decision code and can be recomputed from current evidence when watch events are stale.

## Decisions

Reuse currentPlan, deriveStatus, disarm/rearm decisions and notify dry runs. Keep refinement, semantic conflict review, post-merge checks and result-dependent parent closure in the skill.
