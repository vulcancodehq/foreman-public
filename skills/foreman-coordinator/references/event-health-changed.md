### `health_changed`

Main CI and release failures are advisory. This section covers `health_changed` with `status.state` of `failed`, `release_changed` with `status` of `failed`, `check_failed` with null `pr_number`, and reconcile notices of kind `health` or `release`.

Report a failure event through [Founder notification](durable-writes-founder-notification.md#founder-notification) with cause `main-ci-advisory`, naming the failing checks and the commit, and send the message only on `recorded`. Pass `incident.fingerprint` as `--subject` when the event has one, and otherwise pass the failing commit as `--head`. One notification covers a commit's failure, so a null-PR `check_failed` for a commit already reported needs no second one.

A reconcile `health` or `release` notice is context only: it is already recorded, stays listed while open, and owes no message or founder notification.

File no incident Bug, bind no issue, rerun nothing, revert nothing, and stop no admission. The founder decides when to repair main. A passing result is routine.
