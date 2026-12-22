# fix(lanes): share recovery replacement attempt budgets automatically

## What changed

Plan, plain launch and queued launch derive recovery replacement lineages from the coordinator's filing marker. A launch records the derived replacement link, so later spending stays shared across replacements and split branches.

## Why

A replacement could previously start with three fresh attempts unless the coordinator supplied `--replaces`, allowing repeated replacements to bypass the lineage limit.

## Decisions

Use the existing tracker marker outside fenced code. Conflicting markers or links refuse admission. Unmarked prerequisites retain independent budgets, and explicit `--replaces` keeps its native relation checks.
