# feat(watch): report overdue live lanes and stalled reviews

## What changed

Watch reports live attempts at a configured multiple of recent completed-attempt p90 and armed PRs waiting on current-head changes requested. Status shares the same evidence and distinguishes live work from exited lanes. Durable fingerprints suppress unchanged conditions across polls and restarts.

## Why

A live process alone did not explain unusually long work or review requests waiting for a new commit. These report-only signals give the coordinator age, reference and owner evidence without spending attempts or stopping work.

## Decisions

Duration history uses the latest twenty completed attempts started within thirty days, with at least four samples. Review age uses the latest head-matching changes-requested submission timestamp from GitHub. Existing saved polls without a timestamp remain readable and supply no stalled-review signal.
