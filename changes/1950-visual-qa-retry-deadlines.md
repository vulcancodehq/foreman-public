# fix(visual-qa): schedule Visual QA retries on a dedicated wake schedule

## What changed

- A failed Visual QA assessment on an open pull request is retried when its backoff ends. It no longer waits for the catch-up sweep, and unrelated webhooks or host pressure do not postpone it.
- An assessment that `foreman-qad` refuses for capacity, cancels, or never accepts because it is unreachable or shutting down is retried after 15 seconds, doubling to 5 minutes. It does not count towards the six failures.
- A Visual QA pass that fails on a GitHub or sidecar error uses the same backoff, or waits until GitHub's quota resets when the error gives a reset time.
- An assessment task that panics or stalls while preparing frees the pull request and schedules the next attempt.
- Once shutdown starts, `foremand` sends no new assessment to `foreman-qad`, including one that was still connecting.
- A completed assessment is remembered for as long as its pull request stays on that revision. Before, 256 later results could push it out and the head could be assessed again.

## Why

`AssessmentJobs` recorded when a retry was due, but nothing woke up at that time. The retry waited for the catch-up sweep, which webhooks postpone and host pressure switches off. A capacity refusal recorded no retry time at all.

## Decisions

- `core/wakes.rs` holds a pure schedule: the earliest due time per key, with one run per key. `daemon/reconciler.rs` drives it with at most four runs at once, at least a second between two runs of a key, and a five-minute limit on each run. Later work on event-driven wakeups builds on both.
- A failed pass and a failed assessment have separate wake keys. A pass reruns for whatever revision is live. An assessment retry runs only for the head, base and policy that failed, so an old deadline never starts an assessment of a new head.
- Due times use the injected clock. The spacing between runs uses Tokio time, and the driver sleeps at most 15 seconds, so neither a clock step nor host sleep can hold a retry back for long.
- A refused pull request assessment now waits out its backoff for webhooks and syncs too. Default-branch assessments keep their previous backoff and get no scheduled retry yet (#1956).
- Preparing an assessment is limited to 10 minutes, and a stall there counts as a failure.
- Arming a pull request after a delegated acceptance pass runs after the Visual QA lock is released. In a scheduled run it has its own task, so the run's time limit cannot cut it short.
- `RetryBackoff` moved from the PR checks to `core/wakes.rs` so that both use one definition. Its stored form is unchanged.
