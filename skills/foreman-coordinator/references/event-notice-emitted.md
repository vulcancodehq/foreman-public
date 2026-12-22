### `notice_emitted`

Inspect `notice_id`, `kind` (`info`, `warning`, `action_required`, `stall`, `health`, `release`, `rate_limit`), and `message`. For `stall`, inspect the lane via `foreman reconcile <repo> --json` (`inspect_stalled_lane`) and follow [Stuck-lane ladder](playbook-stuck-lane-ladder.md#stuck-lane-ladder). For `action_required`, follow [Founder notification](durable-writes-founder-notification.md#founder-notification).
