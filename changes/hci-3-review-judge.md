# feat(observability): mirror reviewer and QA jobs and live coordinator judge state

## What changed

- `foreman-pane-bridge` shows running Pair review jobs and Visual QA assessments beside the lanes, in `hc` and `herdr`, on this machine and through `vps-observe`. `--sidecar-interval-secs` sets how often they are read.
- `foreman-coordinatord` writes `active_judge` with the role and the issue to `health.json` while a judge job is open. The coordinator's pane then shows `working`.
- `vps-observe` has the summary `foreman-sidecars` and the transcripts `foreman-log-review` and `foreman-log-qa`.

## Why

Reviews, Visual QA and judge wakes were invisible in the sidebar, so a pull request looked idle while they ran.

## Decisions

- The transcripts need the new policy keys `foreman_log_review` and `foreman_log_qa`. A policy without them stays valid and grants neither.
- Output appears after each model call ends, because the sidecars store it only then.
- Only a job that is queued or runs gets a new pane. Ended jobs share the retention and the 10 places of ended lanes.
