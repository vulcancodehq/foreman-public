# fix(lifecycle): reconcile unbound lanes when their PR merges before exit or issue close

## What changed

- `foreman rearm` records the PR on its lane when it arms or merges the PR.
- A lane with no recorded PR settles as `merged` when a PR that names its issue merges into the default branch, even if the issue closure has not arrived yet.
- A lane that exits after its PR merged settles as `merged` instead of staying `exited`.
- The `issues: closed` webhook settles the lanes of that issue.

## Why

GitHub can deliver a merge before it reports the issue as closed. A lane with no recorded PR then kept running, or stayed `exited` until another merge or a manual `foreman verify`.

## Decisions

- While the issue is open, only a merge into the default branch counts, and only if it is no older than the lane. Foreman keeps the base branch and time of a merge while an unsettled lane can still match it. If it never saw the PR open, the lane waits for the issue to close.
- An exit applies the same rule: it leaves any other merged PR unrecorded, so a later verification cannot settle the lane on it.
- An exited lane still retires only once its issue is closed.
