# fix(planner): enforce real capacity accounting in refine --next and accept bare numeric selectors

## What changed

- `foreman refine --next` returns new drafts only within both the wake budget and the live capacity left after in-progress and written issues. At zero capacity it returns at most one design adoption and no draft, even when the caller's `--count` is stale.
- Candidates whose lanes conflict with running, admitted, written, in-progress or already selected issues are left out. Refine-ahead candidates follow the same rule.
- Issues delayed by a conflict no longer use up the `lanes.refine_ahead` budget, and neither do refine-ahead candidates that conflict or were already tried: the next one in rank is used.
- `bootstrap`, `handover` and `recovery-prompt` accept one bare issue, `2128` or `#2128`, in place of `--under` or `--issue`.

## Why

A full repository still started a draft on every wake, and one wake could draft two issues that touch the same files. Coordinators also had to know whether a number was an Epic before scoping a session.

## Decisions

- Backticked paths in an issue without a lane only change the order of candidates, because prose can name a file that the work does not touch.
- A refine-ahead issue that conflicts with its own armed blocker waits, because the blocker's merge would make the new lane spec stale.
- A bare issue that fails lint is refused, because `repo.state` does not report its kind.
