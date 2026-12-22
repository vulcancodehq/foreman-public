# fix(coordinator): restore the core skill size budget

## What changed

Move the uncovered authority-call procedure verbatim from the coordinator core into a linked playbook section. Keep the design-approval table row and Acceptance-only merge link in the core.

## Why

The rendered core exceeded its existing size budget after design-approval guidance was added, failing main check. The move restores headroom without changing policy or the budget.
