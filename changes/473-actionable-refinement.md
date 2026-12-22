# feat(coordinator): surface actionable refinement before waiting

## What changed

Plans expose refinement capacity and ordered candidates. Watch persists that result and wakes refinement when it becomes actionable or its available work changes, including while a lane runs. The coordinator finishes its bounded pass and fresh launch check before waiting, resuming after urgent gates.

## Why

Available lane capacity should be filled without founder input or an unrelated event.

## Decisions

Keep the existing refinable-set and stopped-lane release triggers. Treat the plan-derived signal as a wake hint and preserve retry bounds and older saved-state compatibility.
