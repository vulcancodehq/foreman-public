# fix(pair): resume divergence reviews after coordinator rulings

## What changed

An answered divergence in the latest recorded round leaves one further review round, including when the original cap was exhausted. A repeated divergence linked to a recorded coordinator or founder ruling is reported as settled and publishes approval, so it no longer blocks the Pair check or Visual QA by itself.

## Why

A coordinator ruling must leave a bounded route to finish review. Previously an exhausted round budget refused resumption, and repeated ruled divergences handed back indefinitely.

## Decisions

Keep existing loop and job fields and CI-fix/rebase budgets. Record bounded Decision headings from the full linked issue body before context truncation. Combined Decision metadata stays inside the shared context budget by omitting the oldest headings only when needed. Missing metadata and unlinked repeats continue to block; defect review is unchanged.
