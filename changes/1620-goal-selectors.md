# fix(cli): restore goal selectors on scoped commands, launch and resume

## What changed

`bootstrap`, `plan`, `refine`, `reconcile`, `handover`, `recovery-prompt`, `launch` and `resume` accept repeatable `--type`, `--priority`, `--label`, `--milestone`, `--issue` and `--under` selectors, or `--goal <path>` with a version 1 goal object. Different dimensions are ANDed and repeated values are ORed. `launch` and `resume` resolve the goal on each call and refuse an issue outside it with exit 1 (`outside_goal`). An invalid or unresolvable goal exits 2.

## Why

The Rust CLI kept only `--under`, so `/foreman coordinate issues …` could not scope a session and nothing stopped an out-of-goal launch.

## Decisions

- The foremand RPCs carry one version 1 `goal` object in place of the `under` list, and foremand resolves it with `foreman-contract`'s `resolve_goal`.
- `reconcile` keeps its stored-hierarchy scope for `--under`-only goals; any other goal uses the resolved goal and its recovery members.
- `bootstrap` `scoped_descendants` and handover anchors come from the `under` roots outside a `not`.
