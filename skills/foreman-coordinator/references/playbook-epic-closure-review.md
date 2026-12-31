### Epic closure review

Never close an epic before a recorded closure review resolves every product and production item. When `foreman lint <repo> --json` reports `epic-complete` or all leaves are closed, run this review before `foreman issue-write <repo> <epic> --close --completed-epic --json`.

Brief at least two independent reviewer agents with the epic, all leaves, their merged PRs, and relevant code paths, without feeding them conclusions. Reconcile the reviews, classify each item, and record it on the epic:

- `product:` gaps are an unmet Goal or Done when, a regression from this wave, or broken sibling parity. File each with `foreman issue-write <repo> --create --basis blocking --remediation-for <carrier> --gap-kind <kind> --leaked-stage <stage>`, plus `--parent <epic>` on Epics, following [Follow-ups](playbook-follow-ups-not-scope-creep.md#follow-ups-not-scope-creep). Record `Resolved: #N`, or `Resolved: accepted D<n>` for an identified, non-superseded founder Decision. An Epic cannot close until every linked product issue is a direct sub-issue closed as completed. A founder acceptance that defers or narrows the epic's own Done when goes through `foreman decide --founder` under scope-amendment rules; a coordinator ruling cannot accept it.
- `production:` outcomes need post-deploy observation. File one deduplicated `needs: human` verification issue, with `--parent <epic>` on Epics (`Resolved: #N`, such as a Task filed by `foreman measure open-verification`), or record `Resolved: observed YYYY-MM-DD <evidence>`. Do not replace production evidence with founder acceptance.
- `foreman:` observations cover Foreman self-improvement, P3 hygiene and unrelated pre-existing issues. Record them with `foreman finding`; they do not gate epic closure.

Record the review as soon as the gaps are filed, then finish that one remediation round in this session. Never file a second remediation round without the founder. After the round closes, do not run a second closure review.

Replace the epic body through `foreman issue-write <repo> <epic> --body-file - --expect-revision <sha256>` (dry run then live), adding `## Closure review`, one `Reviewed YYYY-MM-DD.` line, and the classified items (or `No gaps found.`). Do not copy private snapshots, transcripts, or other repositories' bodies into GitHub. Preview and execute `foreman issue-write <repo> <epic> --close --completed-epic --json` only after every item resolves and every child is closed.

See [Goal closure review](playbook-goal-closure-review.md#goal-closure-review) for a completed scoped goal outside an Epic.
