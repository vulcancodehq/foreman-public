# feat(coordinator): enable streaming launch-on-ready, bounded waits, and admission SLO logging

## What changed

- The coordinator re-plans and launches the newly admitted batch after each live refinement write, while other drafts continue. This repository pilots `lanes.refine_ahead: 0`.
- Each event reader gets an explicit `--max-wait-secs` taken from the scoped plan and the next eligible retry. An empty expiry re-plans even when unrelated PRs are open. Refinement failures are counted per issue revision and escalated once, through a `refine:<issue>:<revision>` alert. `refine --next` passes over that revision until its body changes or the alert expires after 30 days.
- `events.subscribe` ends an idle wait, or a capability's lifetime, when either the monotonic or the wall clock reaches the deadline. The wire format is unchanged.
- `foremand` logs admission evidence under the `foremand::admission` target on each plan, bootstrap and bounded wake: `session`, `eligible_issue_revisions`, `occupied_slots`, `admitted_batch`, `in_flight_refinements`, `hold_reason` and the wait that the coordinator rules give, `recommended_wait_secs`. List fields hold JSON arrays.

## Why

Finished drafts waited for the whole refinement batch before launch, and a sleeping Mac stopped the timer that wakes an idle coordinator. Historical events also could not separate held work from an idle coordinator.

## Decisions

- `foreman init` keeps its `refine_ahead` default until the pilot is measured.
- A plan with an explicit `--today` is hypothetical and logs no evidence. A dated refine call leaves the in-flight drafts alone.
- A wake logs evidence for the goal last planned in that repository. It logs nothing before the first plan after a daemon start.
