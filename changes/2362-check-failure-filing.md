# feat(coordinator): file a Bug for a failed observation check

## What changed

A failed scheduled check can file a Bug if its signed schedule says `on_fail: file_issue` and `coordinatord.yml` sets `checks.allow_issue_filing: true`. The new keys `filing_area`, `filing_priority` and `filing_milestone` supply what the check's `target_issue` does not.

`check.record_outcome` has the modes `file_failure` and `reconcile_failure`. `inspect`, `health.json` and the alerts show how a filing ended.

## Why

The founder had to open an issue by hand for every failed check.

## Decisions

- A telemetry failure is filed only after a second failed read on the next run. A telemetry failure that only a judge saw is not filed, because a read cannot confirm it.
- A Bug is requested again only after a proven refusal, at most three times. After a lost answer or a crash the daemon only searches open and closed issues, and tells the founder if it finds nothing.
- The result waits for the filing, so that it can name the filed or linked issue.
- A filed Bug is titled after its check and not with the goal's `case_title_prefix`, so that filing alone never admits it as work of the goal.
