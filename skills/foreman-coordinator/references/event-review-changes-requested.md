### `review_changes_requested`

Read the current-head review findings on `pr_number` (`round`). If rounds stay within the configured cap and findings are actionable inside scope, resume a parked or exited lane with `foreman resume <repo> <issue> --reason review_changes_requested --json`. If rounds oscillate or exceed the cap, apply [Subtractive ruling](playbook-subtractive-ruling.md#subtractive-ruling) or escalate under the [shared grant policy](grant-policy.md#shared-grant-policy-interactive-and-afk).
