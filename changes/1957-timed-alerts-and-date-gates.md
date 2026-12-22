# fix(supervision): fire time-based PR alerts and not_before gates on time

## What changed

- `foremand` emits `pr_attention_changed` for `disarmed` alerts, `clean-disarmed`, `review-stalled` and `required-check-missing` when their threshold passes. It no longer needs a webhook or a sync, and host pressure does not delay it. If a branch comparison with GitHub is in progress, the alert follows when that ends.
- An issue held only by `not_before` emits `became_ready` when that UTC date begins.
- After a restart, alerts resume for every repository that has synced before, even if GitHub is unreachable or `foremand` starts without GitHub credentials.
- Scheduled work starts as its due second begins. Before, it could start almost a second late.

## Why

These conditions become true because time passes, but `foremand` only evaluated them when a webhook, a sync or a sidecar observation arrived. A 30-minute disarm alert was seen 24 minutes late.

## Decisions

- Two pure functions in `foreman-contract`, `next_attention_change` and `next_date_gate`, return the next instant at which time alone changes a result. `evaluate_pr_attention` takes its thresholds from the same rules, so the two cannot disagree.
- Every projection of a repository schedules its next threshold on the wake schedule from #1950, under a new `Watch` key. A repository with no pending threshold schedules nothing. A wake whose threshold no longer applies runs once and settles.
- A scheduled run does nothing for a repository that has never synced, even if webhooks have already recorded a state for it. Webhooks and the first sync still report its due alerts. If a sync is in progress, the run waits for it first, so a threshold that passes just before the first sync is recorded is not lost.
- The limit of four concurrent runs counts only Visual QA, so slow Visual QA passes cannot hold an alert back.
- The wake driver looks for synced repositories when it starts, so this does not depend on catch-up sync. Alerts do not wait for the first sync either. They work from stored data, so an alert can precede the news that its pull request merged while `foremand` was down.
- Branch comparisons are lost on a restart, and without them a stale issue looks ready. When one is missing, a scheduled run still emits alerts but keeps the previous readiness. It retries after 15 seconds, doubling to 5 minutes. Projections from webhooks, syncs and sidecar observations are unchanged.
- A scheduled run waits at most 60 seconds for branch comparisons, then goes on without them in the same way. Otherwise a slow GitHub could use up the run's five-minute limit and cancel every alert. Comparisons that finished are kept for the retry.

## Known limits

- A lane that exits does not schedule its `required-check-missing` threshold by itself. The next webhook, sync or scheduled run does (#1959).
- If GitHub is unreachable when a `not_before` date begins, and an open issue in the repository has no branch comparison yet, `became_ready` waits until GitHub answers.
