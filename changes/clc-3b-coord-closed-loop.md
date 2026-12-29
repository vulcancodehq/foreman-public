# feat(coordinatord): add guarded bounded extra-check cycle controller and inspect history

## What changed

- One entry of `extra_required_checks` can set `perf_cycles` with `max_cycles` from 1 to 4 (default 3). `foreman-coordinatord` then reads the receipt of `M4 Perf Proof`, drafts the specification of the open PR again if the improvement is missing or too small, and resumes the lane with a note about the measurement.
- A receipt counts only for the current repository, PR, issue, case, base and head. A stale base is held once with `extra_check_stale_base`. Cycles that run out are held once with `extra_check_cycles_exhausted`.
- `inspect` lists `extra_check_cycles` with their measurements.
- A failed extra required check raises one alert instead of two. If ordinary checks failed too, the wake judge sees only those.

## Why

A performance fix that fell short of its live measurement stopped at the founder after one attempt, although the measurement says where the time is spent.

## Decisions

- Cycle state is one versioned `pending_work` row for each PR. There is no migration.
- The review of pull requests only classifies a proof. Work starts under the same admission guards as every other lane.
- After a draft is applied, the lane resumes in the next pass, so that pause, armed PRs and lane slots are read again.
