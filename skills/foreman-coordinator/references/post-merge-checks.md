## Post-merge checks

After `pr_merged` or a reconcile `verify_merged_pr` action, run `foreman verify <repo> --json` to confirm merged PRs, transition their lane records to `merged`, and reclaim their CoW workspaces and port leases.

After a verified merge whose closing issues declare performance root confirmations, run `foreman measure open-verification <repo> --pr <pr> --publish --json`. The command files verification Tasks, copies parentage and gates, and repairs partial writes on rerun. Start confirmations explicitly using [Performance measurement](playbook-performance-measurement.md#performance-measurement).

Work each coordinator-owed post-merge item recorded in a closing issue's dated Decision. Read its issue and referenced Decision, carry out the owed work, and record its outcome on the same closed issue with `foreman issue-write <repo> <issue> --append-decision --by coordinator --summary 'post-merge outcome for D<n>' --body-file -`. Use non-blank outcome text without quoting the Done-when item; record `not needed` when the work became moot.

When every leaf of an Epic is closed or `foreman lint <repo> --json` reports `epic-complete`, run [Epic closure review](playbook-epic-closure-review.md#epic-closure-review) before running `foreman issue-write <repo> <epic> --close --completed-epic --json`.

If default-branch checks fail after a merge (`health_changed` with `status.state` of `failed`, or `check_failed` with null `pr_number`), send the advisory notification in [health_changed](event-health-changed.md#health_changed). Admission continues and armed PRs stay armed.

For a confirmed regression, use [Post-merge regression](post-merge-regression.md#post-merge-regression).
