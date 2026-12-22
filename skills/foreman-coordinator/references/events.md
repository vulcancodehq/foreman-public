## Events

The output contract defines [watch events](https://github.com/vulcancodehq/foreman/blob/main/contract/schema/watch-event.schema.json), [command results](https://github.com/vulcancodehq/foreman/blob/main/contract/schema/command-results.schema.json) and [runtime errors](https://github.com/vulcancodehq/foreman/blob/main/contract/schema/command-error.schema.json). Read `dry_run` before `action`, `status`, or nested actions. When `dry_run: true`, the result previews the live-equivalent action and nothing was written.

- [Mechanical and informational events](events-mechanical.md#mechanical-and-informational-events).
- [`lane_exited`](event-lane-exited.md#lane_exited).
- [`pr_opened`](event-pr-opened.md#pr_opened).
- [`pr_conflict_detected`](event-pr-conflict-detected.md#pr_conflict_detected).
- [`pr_attention_changed`](event-pr-attention-changed.md#pr_attention_changed).
- [`check_failed`](event-check-failed.md#check_failed).
- [`review_changes_requested`](event-review-changes-requested.md#review_changes_requested).
- [`health_changed`](event-health-changed.md#health_changed).
- [`notice_emitted`](event-notice-emitted.md#notice_emitted).
- [`rate_limit_alert`](event-rate-limit-alert.md#rate_limit_alert).
- [`host_pressure_changed`](event-host-pressure-changed.md#host_pressure_changed).
