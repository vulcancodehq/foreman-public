### `check_failed`

Check `pr_number`, `check_name`, and `head_sha`. When `pr_number` is null, the default branch failed: follow [health_changed](event-health-changed.md#health_changed). When `pr_number` is present, read `gh pr view <pr> --repo <repo> --json reviews,comments,files,mergeStateStatus,autoMergeRequest,statusCheckRollup` and route through [Own-PR check failures](playbook-own-pr-check-failures.md#own-pr-check-failures); for an in-scope failure on a parked or exited lane, resume with `foreman resume <repo> <issue> --reason check_failed --json`.
