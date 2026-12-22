### `health_changed`

On `status.state` of `failed` (`source`, `infrastructure`, or `release`), run a fresh `foreman plan <repo> --json` and reconcile every `recovery.incidents[]` row through [Main incident](playbook-main-incident.md#main-incident). A release alert absent from `recovery.incidents[]` is advisory: report it through [Founder notification](durable-writes-founder-notification.md#founder-notification) with cause `main-ci-advisory` without filing a Bug, rerunning jobs, or stopping admission.
