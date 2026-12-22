### Epic closure review

Never close an epic before a recorded closure review resolves every product and production item. When `foreman lint <repo> --json` reports `epic-complete` or all leaves are closed, run this review before `foreman issue-write <repo> <epic> --close --completed-epic --json`.

Brief at least two independent reviewer agents with the epic, all leaves, their merged PRs, and relevant code paths, without feeding them conclusions. Reconcile the reviews, classify each item, and record it on the epic:

- `product:` gaps get a deduplicated local issue through `foreman issue-write <repo> --create --basis blocking`, following [Follow-ups](playbook-follow-ups-not-scope-creep.md#follow-ups-not-scope-creep). The gap blocks closure until filed or accepted; do not make that follow-up a sub-issue merely to hold the epic open. Record `Resolved: #N`, or `Resolved: accepted D<n>` for an identified, non-superseded founder Decision. A founder acceptance that defers or narrows the epic's own Done when goes through `foreman decide --founder` under scope-amendment rules; a coordinator ruling cannot accept it.
- `production:` outcomes get a verification sub-issue under the epic (`Resolved: #N`, such as a Task filed by `foreman measure open-verification`) or an after-deploy observation (`Resolved: observed YYYY-MM-DD <evidence>`). Do not replace production evidence with founder acceptance.
- `foreman:` observations concern Foreman self-improvement, never product delivery. Record them with `foreman finding`; they do not gate epic closure.

Replace the epic body through `foreman issue-write <repo> <epic> --body-file - --expect-revision <sha256>` (dry run then live), adding `## Closure review`, one `Reviewed YYYY-MM-DD.` line, and the classified items (or `No gaps found.`). Do not copy private snapshots, transcripts, or other repositories' bodies into GitHub. Preview and execute `foreman issue-write <repo> <epic> --close --completed-epic --json` only after every item resolves and every child is closed.

See [Goal closure review](playbook-goal-closure-review.md#goal-closure-review) for a completed scoped goal outside an Epic.
